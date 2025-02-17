use anyhow::{bail, Context, Result};
use colored::Colorize;
use itertools::Itertools;
use vinter_common::{ComboCrashImage, ComboCrashImageHash};

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Command;

use vinter_common::{
    config::Test, CrashMetadata, CrashPersistenceType, IncludeNT,
    SemanticState, SemanticStateHash,
};

fn diff(file1: &Path, file2: &Path) {
    let status = Command::new("diff")
        .arg("-a")
        .arg("-u1")
        .arg("--color")
        .arg("--")
        .arg(file1.to_str().unwrap())
        .arg(file2.to_str().unwrap())
        .status()
        .expect("Failed to run git diff");
    if status.code().map(|c| c > 1).unwrap_or(true) {
        println!("{}: git diff {:?} {:?}", status, file1, file2);
    }
}

fn print_diffs_first(mut files: impl Iterator<Item = PathBuf>) {
    let first = files.next().unwrap();

    files.for_each(|file| {
        if file != first {
            diff(&first, &file);
        }
    })
}

fn print_diffs_consecutive(mut files: impl Iterator<Item = PathBuf>) {
    let mut prev = files.next().unwrap();

    files.for_each(|file| {
        diff(&prev, &file);
        prev = file;
    })
}

#[derive(Clone)]
struct CheckpointFence {
    fence_id: usize,
    states: BTreeSet<SemanticStateHash>,
    dirty_lines: BTreeSet<usize>,
}

/// Get the earliest crash by fence id leading to this crash image.
fn earliest_crash(crash_image: &ComboCrashImage) -> &CrashMetadata {
    // unwrap: Every crash image always has at least one crash image
    crash_image
        .originating_crashes
        .iter()
        .reduce(|acc, e| acc.min(e))
        .unwrap()
}

fn order_crash_images(a: &ComboCrashImage, b: &ComboCrashImage) -> Ordering {
    earliest_crash(a).cmp(earliest_crash(b))
}

/// Get the earliest crash image leading to this semantic state.
fn earliest_crash_image<'a>(
    crash_images: &'a HashMap<ComboCrashImageHash, ComboCrashImage>,
    state: &SemanticState,
) -> &'a ComboCrashImage {
    // unwrap: Every semantic state always has at least one crash image
    state
        .originating_images
        .iter()
        .map(|hash| &crash_images[hash])
        .reduce(|acc, e| match order_crash_images(acc, e) {
            Ordering::Less | Ordering::Equal => acc,
            Ordering::Greater => e,
        })
        .unwrap()
}

fn order_semantic_states<'a>(
    crash_images: &'a HashMap<ComboCrashImageHash, ComboCrashImage>,
) -> impl Fn(&SemanticState, &SemanticState) -> Ordering + 'a {
    |a, b| {
        order_crash_images(
            earliest_crash_image(crash_images, a),
            earliest_crash_image(crash_images, b),
        )
    }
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
    pub fn new(results_path: PathBuf) -> Result<ResultAnalyzer> {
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

    /// Check whether any states would benefit from additional partial NT store analysis.
    /// A state is NT store dependent if it appears at any fence only with NT stores included.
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
                        chunk.iter().all(|crash| match crash.persistence_type {
                            CrashPersistenceType::FullyPersisted { ref include_nt, .. }
                            | CrashPersistenceType::StrictSubsetPersisted {
                                ref include_nt, ..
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

    fn sorted_semantic_state_paths<'a>(
        &'a self,
        hashes: impl Iterator<Item = SemanticStateHash>,
    ) -> impl Iterator<Item = PathBuf> + 'a {
        let cmp = order_semantic_states(&self.crash_images);
        let mut states: Vec<&SemanticState> = hashes.map(|h| &self.semantic_states[&h]).collect();
        states.sort_by(|a, b| cmp(a, b));
        states.into_iter().map(|s| {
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

    /// Format a semantic state hash for output.
    fn format_state_hash(&self, state: &SemanticStateHash) -> String {
        if let Some(rename) = self.state_rename.get(state) {
            rename.clone()
        } else {
            state.get_hash().to_string()
        }
    }

    /// Print a user-readable header for the analyzed test case.
    pub fn print_header(&self) {
        println!("{} {}", "Test:".bold(), self.test_name.bold());
        println!("");

        // Format command with one checkpoint per line.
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

    /// Analyze crash consistency properties of each checkpoint.
    pub fn analyze_checkpoints(&self, diff: bool, verbose: bool) -> Result<()> {
        let (checkpoint_start, checkpoint_end) = self.test.checkpoint_range.unwrap();

        // Which states were discovered from checkpoint <key> to <key+1>?
        let mut checkpoint_states: BTreeMap<isize, BTreeSet<SemanticStateHash>> = BTreeMap::new();
        // Holds the first fence after each checkpoint.
        let mut checkpoint_first_fence: HashMap<isize, CheckpointFence> = HashMap::new();
        // Does this state have a originating crash where all lines were fully persisted?
        let mut state_has_fully_persisted: HashSet<SemanticStateHash> = HashSet::new();

        // Populate the maps and sets above.
        for state in &self.sorted_states {
            if !state.successful {
                println!(
                    "{} {}",
                    self.format_state_hash(&state.hash).red(),
                    ": state extraction not successful".red()
                );
            }

            for image_hash in &state.originating_images {
                for crash in &self
                    .crash_images
                    .get(image_hash)
                    .unwrap()
                    .originating_crashes
                {
                    if let CrashPersistenceType::FullyPersisted { .. } = crash.persistence_type {
                        state_has_fully_persisted.insert(state.hash.clone());
                    }
                    let checkpoint_id = crash.checkpoint_id;
                    checkpoint_states
                        .entry(checkpoint_id)
                        .or_default()
                        .insert(state.hash.clone());

                    // Is this fence earlier than the previous earliest fence (if any)?
                    if checkpoint_first_fence
                        .get(&checkpoint_id)
                        .map(|s| s.fence_id > crash.fence_id)
                        .unwrap_or(true)
                    {
                        checkpoint_first_fence.insert(
                            checkpoint_id,
                            CheckpointFence {
                                fence_id: crash.fence_id,
                                states: BTreeSet::new(),
                                dirty_lines: BTreeSet::new(),
                            },
                        );
                    }
                    // Track all states and fully persisted images that originate from this checkpoint's first fence.
                    let cp_fence = checkpoint_first_fence.get_mut(&checkpoint_id).unwrap();
                    if cp_fence.fence_id == crash.fence_id {
                        cp_fence.states.insert(state.hash.clone());

                        if let CrashPersistenceType::FullyPersisted {
                            persisted_lines, ..
                        } = &crash.persistence_type
                        {
                            for &line in persisted_lines {
                                cp_fence.dirty_lines.insert(line);
                            }
                        }
                    }
                }
            }
        }

        macro_rules! format_state {
            ($state_hash:expr) => {
                if state_has_fully_persisted.contains($state_hash) {
                    self.format_state_hash($state_hash).green()
                } else {
                    self.format_state_hash($state_hash).magenta()
                }
            };
        }

        for (checkpoint, states) in checkpoint_states {
            if checkpoint < checkpoint_start || checkpoint >= checkpoint_end {
                continue;
            }

            let next_fence = if let Some(cp) = checkpoint_first_fence.get(&(checkpoint + 1)) {
                cp
            } else {
                println!(
                    "{}",
                    format!("no first fence for checkpoint {}", checkpoint + 1).red()
                );
                continue;
            };

            let states = {
                let mut v: Vec<SemanticStateHash> = states.iter().cloned().collect();
                // Since we always generate crash images at checkpoints, the state at the first
                // fence is also a valid state of the previous checkpoint range. With FPT, failure
                // point deduplication might have skipped that crash image, so we add it back here.
                for final_state in &next_fence.states {
                    if !states.contains(final_state) {
                        v.push(final_state.clone());
                    }
                }
                let cmp = order_semantic_states(&self.crash_images);
                v.sort_by(|a, b| cmp(&self.semantic_states[a], &self.semantic_states[b]));
                v
            };

            println!("\nCheckpoint {} -> {}:", checkpoint, checkpoint + 1);
            if verbose {
                println!(
                    "{}",
                    format!(
                        "Trace entries {} -> {}",
                        checkpoint_first_fence.get(&checkpoint).unwrap().fence_id,
                        checkpoint_first_fence
                            .get(&(checkpoint + 1))
                            .unwrap()
                            .fence_id
                    )
                    .white()
                );
            }
            println!(
                "{} states: {}",
                states.len(),
                states.iter().map(|state| format_state!(state)).join(", ")
            );

            let final_state_count = next_fence.states.len();

            if final_state_count > 1 {
                println!(
                    "{} {} {}",
                    final_state_count.to_string().red(),
                    "final states: ".red(),
                    next_fence
                        .states
                        .iter()
                        .map(|state| format_state!(state))
                        .join(", ")
                );
                if verbose {
                    println!(
                        "{}",
                        format!(
                            "Dirty cache lines at checkpoint: {}",
                            next_fence
                                .dirty_lines
                                .iter()
                                .map(|line| line.to_string())
                                .join(", ")
                        )
                        .white()
                    );
                }
                if diff {
                    print_diffs_first(
                        self.sorted_semantic_state_paths(next_fence.states.iter().cloned()),
                    );
                }
            } else {
                println!(
                    "{} {}",
                    "Single final state: ".green(),
                    self.format_state_hash(next_fence.states.first().unwrap())
                        .green()
                );
            }
            if states.len() <= 2 {
                if final_state_count > 1 {
                    println!("{}", "(atomic)".yellow());
                } else {
                    println!("{}", "atomic".green());
                }
            } else {
                println!("{}", "not atomic".red());
                if diff {
                    print_diffs_consecutive(
                        self.sorted_semantic_state_paths(states.iter().cloned()),
                    );
                }
            }
        }

        Ok(())
    }

    /// Analyze whether images with partial NT stores should be generated.
    pub fn analyze_nt(&self, verbose: bool) -> Result<()> {
        let nt_states = self.find_nt_dependent_states();
        let msg = format!("{} NT-dependent states", nt_states.len());
        println!(
            "{}",
            if nt_states.is_empty() {
                msg.green()
            } else {
                msg.yellow()
            },
        );
        for (state, crashes) in &nt_states {
            println!("{}", self.format_state_hash(&state.hash));
            if verbose {
                println!(" └ with crashes at:");
                for crash in crashes {
                    println!(
                        "    - fence {} {:?}",
                        crash.fence_id, crash.persistence_type
                    );
                }
            }
            for fence_id in crashes.iter().map(|crash| crash.fence_id).unique() {
                println!(
                    " └ other states at fence {}: {}",
                    fence_id,
                    self.semantic_states
                        .values()
                        .filter(|s| s.hash != state.hash)
                        .filter(|state| {
                            state.originating_images.iter().any(|image_hash| {
                                self.crash_images[image_hash]
                                    .originating_crashes
                                    .iter()
                                    .any(|crash| crash.fence_id == fence_id)
                            })
                        })
                        .map(|state| self.format_state_hash(&state.hash))
                        .join(", ")
                )
            }
        }

        // Write results to a file to be picked up by a re-run of the crash image generator.
        let crashes: Vec<&CrashMetadata> = nt_states
            .iter()
            .map(|(_, crashes)| crashes.iter())
            .flatten()
            .copied()
            .collect();
        let file = File::create(self.results_path.join("nt_crashes.yaml"))
            .context("could not create nt_crashes.yaml")?;
        serde_yaml::to_writer(&file, &crashes).context("failed writing nt_crashes.yaml")?;
        Ok(())
    }

    /// Print the origins of the discovered states.
    pub fn print_origins(&self) {
        for state in &self.sorted_states {
            let mut fences: BTreeMap<usize, &CrashMetadata> = BTreeMap::new();
            for image_hash in &state.originating_images {
                for crash in &self.crash_images[image_hash].originating_crashes {
                    let entry = fences.entry(crash.fence_id).or_insert(crash);
                    // Choose "best" image type: Full > Nothing > rest
                    match crash.persistence_type {
                        CrashPersistenceType::FullyPersisted { .. } => *entry = crash,
                        CrashPersistenceType::NothingPersisted { .. } => {
                            match entry.persistence_type {
                                CrashPersistenceType::FullyPersisted { .. } => {}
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
                match crash.persistence_type {
                    CrashPersistenceType::FullyPersisted { .. } => {
                        println!("{}", fence_str.green())
                    }
                    CrashPersistenceType::StrictSubsetPersisted {
                        ref dirty_lines, ..
                    } => {
                        println!(
                            "{} (dirty lines: {})",
                            fence_str.purple(),
                            dirty_lines.iter().join(", ")
                        )
                    }
                    CrashPersistenceType::NothingPersisted
                    | CrashPersistenceType::NVMeRandomImage => {
                        println!("{}", fence_str.normal())
                    }
                    CrashPersistenceType::NoWrites => println!("{} (no writes)", fence_str.white()),
                }
            }
        }
    }
}

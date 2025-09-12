use serde::Serialize;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use walkdir::WalkDir;

#[derive(Serialize)]
struct FileAttrs {
    typeflag: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    target: Option<String>,
    st_ino: u64,
    st_mode: u32,
    st_nlink: u64,
    st_uid: u32,
    st_gid: u32,
    st_size: u64,
    st_blocks: u64,
    st_atim_sec: i64,
    st_atim_nsec: i64,
    st_mtim_sec: i64,
    st_mtim_nsec: i64,
    st_ctim_sec: i64,
    st_ctim_nsec: i64,
}

trait SkipVal {
    fn skip() -> Self;
}

impl SkipVal for u64 {
    fn skip() -> Self {
        u64::MAX
    }
}

impl SkipVal for i64 {
    fn skip() -> Self {
        -1
    }
}

fn value_or_skip<T: SkipVal>(val: T, skip: bool) -> T {
    if skip {
        T::skip()
    } else {
        val
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (path, dump_contents) = match args.len() {
        2 => (&args[1], false),
        3 if args[1] == "--contents" => (&args[2], true),
        _ => {
            println!("usage: {} [--contents] <path>", args[0]);
            std::process::exit(1);
        }
    };
    let skip_blocks = std::env::var("FS_DUMP_SKIP_BLOCKS")
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    let skip_timestamps = std::env::var("FS_DUMP_SKIP_TIMESTAMPS")
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    let mut result = BTreeMap::new();
    for entry in WalkDir::new(path) {
        let entry = entry.expect("could not read dir entry");
        let metadata = entry.metadata().expect("could not retrieve file metadata");
        result.insert(
            entry.path().to_string_lossy().into_owned(),
            FileAttrs {
                typeflag: match entry.file_type() {
                    t if t.is_file() => "F",
                    t if t.is_dir() => "D",
                    t if t.is_symlink() => "SL",
                    _ => panic!("unexpected file type at {}", entry.path().display()),
                }
                .to_string(),
                content: if dump_contents && entry.file_type().is_file() {
                    let mut file = File::open(entry.path()).expect("could not open file");
                    let mut contents = String::new();
                    file.read_to_string(&mut contents)
                        .expect("could not read file contents");
                    Some(contents)
                } else {
                    None
                },
                target: if dump_contents && entry.file_type().is_symlink() {
                    Some(
                        std::fs::read_link(entry.path())
                            .expect("could not read symlink")
                            .to_string_lossy()
                            .into_owned(),
                    )
                } else {
                    None
                },
                st_ino: metadata.ino(),
                st_mode: metadata.mode(),
                st_nlink: metadata.nlink(),
                st_uid: metadata.uid(),
                st_gid: metadata.gid(),
                st_size: metadata.size(),
                st_blocks: value_or_skip(metadata.blocks(), skip_blocks),
                st_atim_sec: value_or_skip(metadata.atime(), skip_timestamps),
                st_atim_nsec: value_or_skip(metadata.atime_nsec(), skip_timestamps),
                st_mtim_sec: value_or_skip(metadata.mtime(), skip_timestamps),
                st_mtim_nsec: value_or_skip(metadata.mtime_nsec(), skip_timestamps),
                st_ctim_sec: value_or_skip(metadata.ctime(), skip_timestamps),
                st_ctim_nsec: value_or_skip(metadata.ctime_nsec(), skip_timestamps),
            },
        );
    }

    let is_qemu = std::env::var("QEMU_FS_DUMP")
        .map(|v| v == "1")
        .unwrap_or(false);
    if is_qemu {
        println!("QEMU_FS_DUMP START");
    }
    serde_json::to_writer_pretty(std::io::stdout(), &result).expect("could not serialize JSON");
    if is_qemu {
        println!("QEMU_FS_DUMP END");
    }
}

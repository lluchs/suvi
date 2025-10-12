use criterion::{criterion_group, criterion_main, BatchSize, BenchmarkId, Criterion};
use memory_image::{MemoryImage, MemoryImageMmap, MemoryImageVec};
use tempfile::NamedTempFile;

const MB: usize = 1 << 20;

fn bench_images_clone(c: &mut Criterion) {
    let mut group = c.benchmark_group("MemoryImage clone");
    for &size in [5 * MB, 100 * MB].iter() {
        macro_rules! bench {
            ($name: expr, $cons: expr) => {
                group.bench_with_input(BenchmarkId::new($name, size), &size, |b, _size| {
                    let mut image = $cons;
                    image.fill(0xFF);
                    b.iter_batched_ref(|| (), |_| image.try_clone().unwrap(), BatchSize::LargeInput)
                });
            };
        }

        bench!(
            "mmap",
            MemoryImageMmap::new_in(std::env::current_dir().unwrap(), size).unwrap()
        );
        bench!("Vec", MemoryImageVec::new(size));
    }
    group.finish();
}

fn bench_images_persist(c: &mut Criterion) {
    let mut group = c.benchmark_group("MemoryImage persist");
    for &size in [5 * MB, 100 * MB].iter() {
        macro_rules! bench {
            ($name: expr, $cons: expr) => {
                group.bench_with_input(BenchmarkId::new($name, size), &size, |b, _size| {
                    let mut image = $cons;
                    image.fill(0xFF);
                    b.iter_batched_ref(
                        || NamedTempFile::new_in(std::env::current_dir().unwrap()).unwrap(),
                        |f| {
                            image.persist(f.as_file_mut()).unwrap();
                        },
                        BatchSize::LargeInput,
                    )
                });
            };
        }

        bench!(
            "mmap",
            MemoryImageMmap::new_in(std::env::current_dir().unwrap(), size).unwrap()
        );
        bench!("Vec", MemoryImageVec::new(size));
    }
    group.finish();
}

/// Benchmark that simulates crash image gerenation.
/// - clone the image
/// - modify slightly
/// - calculate hash
fn bench_images_clone_memo_hash(c: &mut Criterion) {
    let mut group = c.benchmark_group("MemoryImage clone and memo hash");
    for &size in [5 * MB, 100 * MB].iter() {
        for memo_log2 in 1..=10 {
            macro_rules! bench {
                ($name: expr, $cons: expr) => {
                    group.bench_with_input(
                        BenchmarkId::new($name, format!("size={} level={}", size, memo_log2)),
                        &size,
                        |b, _size| {
                            let mut image = $cons;
                            image.set_memo_hash_level(memo_log2);
                            image.fill(0xFF);
                            image.memoize_hash();
                            b.iter_batched_ref(
                                || (),
                                |_| {
                                    let mut clone = image.try_clone().unwrap();
                                    let off = 1 << 15;
                                    clone[off] = 42;
                                    clone.invalidate_hash(off..(off + 1));
                                    clone.hash()
                                },
                                BatchSize::LargeInput,
                            )
                        },
                    );
                };
            }

            bench!(
                "mmap",
                MemoryImageMmap::new_in(std::env::current_dir().unwrap(), size).unwrap()
            );
            bench!("Vec", MemoryImageVec::new(size));
        }
    }
    group.finish();
}

fn bench_images_clone_full_hash(c: &mut Criterion) {
    let mut group = c.benchmark_group("MemoryImage clone and full hash");
    for &size in [5 * MB, 100 * MB].iter() {
        macro_rules! bench {
            ($name: expr, $cons: expr) => {
                group.bench_with_input(BenchmarkId::new($name, size), &size, |b, _size| {
                    let mut image = $cons;
                    image.fill(0xFF);
                    b.iter_batched_ref(
                        || (),
                        |_| {
                            let mut clone = image.try_clone().unwrap();
                            let off = 1 << 15;
                            clone[off] = 42;
                            blake3::hash(&clone)
                        },
                        BatchSize::LargeInput,
                    )
                });
            };
        }

        bench!(
            "mmap",
            MemoryImageMmap::new_in(std::env::current_dir().unwrap(), size).unwrap()
        );
        bench!("Vec", MemoryImageVec::new(size));
    }
    group.finish();
}

criterion_group!(
    benches,
    bench_images_clone,
    bench_images_persist,
    bench_images_clone_memo_hash,
    bench_images_clone_full_hash,
);
criterion_main!(benches);

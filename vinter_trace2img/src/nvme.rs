use anyhow::{Context, Result};
use core::ops::Range;
use std::{collections::HashSet, fs::File, io::Write};

use itertools::Itertools;
use vinter_common::CrashImageHash;

pub struct NVMeImagePool {
    crash_dir: String,
    size: usize,
    size_max: usize,
    hashes: HashSet<CrashImageHash>,
}

impl NVMeImagePool {
    pub fn new(work_dir: &String) -> Result<Self> {
        let crash_dir = format!("{}/crash_images", work_dir);
        std::fs::create_dir(crash_dir.as_str())
            .context("could not create crash images directory")?;
        Ok(Self {
            crash_dir,
            size: 0,
            size_max: usize::MAX,
            hashes: HashSet::new(),
        })
    }

    pub fn with_limit(work_dir: &String, limit: usize) -> Result<Self> {
        let mut pool = Self::new(work_dir)?;
        pool.size_max = limit;
        Ok(pool)
    }

    pub fn persist(&mut self, data: &[u8]) -> Result<(bool, CrashImageHash)> {
        let hash = CrashImageHash::new(blake3::hash(data));
        if self.hashes.insert(hash.clone()) {
            // first time encountering this hash
            self.size += data.len();
            if self.size > self.size_max {
                panic!("image pool size limit exceeded");
            }
            let path = format!("{}/{}.raw", self.crash_dir, hash.get_hash().to_hex());
            let mut file =
                File::create(path.as_str()).with_context(|| format!("could not open {}", path))?;
            file.write_all(data).context("could not dump image")?;
            Ok((true, hash))
        } else {
            Ok((false, hash))
        }
    }
}

#[derive(Debug, Clone)]
pub struct NVMeStore {
    pub address: usize,
    pub data: Vec<u8>,
}

impl NVMeStore {
    pub fn address_start(&self) -> usize {
        self.address
    }

    pub fn address_end(&self) -> usize {
        self.address + self.data.len()
    }

    pub fn address_range(&self) -> Range<usize> {
        self.address_start()..self.address_end()
    }
}

/// nvme persistency model.
///
/// all writes that are not separated by a flush may be reordered.
pub struct NvmeDevice {
    pub persisted_content: Vec<u8>,
    // NOTE: we do not use a construct like OrderedWriteLines here.
    // It might happen that when we create permutations, writes to the same block are reordered.
    // But that doesn't matter because when we take partial permutations, no state can appear
    // that could not have appeared otherwise.
    pub unpersisted_content: Vec<NVMeStore>,
}

// TODO
const NVME_RANDOM_IMAGES_MAX_AMOUNT: Option<usize> = Some(25);

const NVME_ATOMIC_BLOCK_SIZE_SHIFT: usize = 9;
const NVME_ATOMIC_BLOCK_SIZE: usize = 1 << NVME_ATOMIC_BLOCK_SIZE_SHIFT;
const NVME_ATOMIC_BLOCK_SIZE_MASK: usize = (1 << NVME_ATOMIC_BLOCK_SIZE_SHIFT) - 1;

impl NvmeDevice {
    pub fn new(persisted_content: Vec<u8>) -> Self {
        Self {
            persisted_content,
            unpersisted_content: Vec::new(),
        }
    }

    pub fn generate_nothing_persisted_image(&self, pool: &mut NVMeImagePool) -> CrashImageHash {
        let (_, hash) = pool.persist(self.persisted_content.as_slice()).unwrap();
        hash
    }

    pub fn generate_everything_persisted_image(&self, pool: &mut NVMeImagePool) -> CrashImageHash {
        let mut img: Vec<u8> = self.persisted_content.clone();
        for store in self.unpersisted_content.iter() {
            img[store.address_range()].copy_from_slice(store.data.as_slice());
        }
        let (_, hash) = pool.persist(img.as_slice()).unwrap();
        hash
    }

    pub fn generate_random_images(
        &self,
        pool: &mut NVMeImagePool,
        rng: &mut fastrand::Rng,
    ) -> HashSet<CrashImageHash> {
        let mut img: Vec<u8> = vec![0u8; self.persisted_content.len()];
        let mut hashes = HashSet::new();

        if self.unpersisted_content.is_empty() {
            return hashes;
        }

        // TODO use exhaustive if there are less than NVME_RANDOM_IMAGES_MAX_AMOUNT exhaustive
        // images, like vinter does.

        if let Some(amount) = NVME_RANDOM_IMAGES_MAX_AMOUNT {
            let mut indices: Vec<usize> = (0..self.unpersisted_content.len()).collect();
            for _ in 0..amount {
                rng.shuffle(indices.as_mut_slice());
                let partial_index = rng.usize(1..=self.unpersisted_content.len());
                img[..].copy_from_slice(self.persisted_content.as_slice());
                for store in indices[..partial_index]
                    .iter()
                    .map(|idx| &self.unpersisted_content[*idx])
                {
                    img[store.address_range()].copy_from_slice(store.data.as_slice());
                }
                let (_, hash) = pool.persist(img.as_slice()).unwrap();
                hashes.insert(hash);
            }
        } else {
            for indices in
                (0..self.unpersisted_content.len()).permutations(self.unpersisted_content.len())
            {
                img[..].copy_from_slice(self.persisted_content.as_slice());
                for store in indices
                    .into_iter()
                    .map(|idx| &self.unpersisted_content[idx])
                {
                    img[store.address_range()].copy_from_slice(store.data.as_slice());
                    // create one crash image in every loop execution here, to simulate partial
                    // permutations
                    let (_, hash) = pool.persist(img.as_slice()).unwrap();
                    hashes.insert(hash);
                }
            }
        }
        hashes
    }

    pub fn write(&mut self, address: usize, data: Vec<u8>) {
        if (address & NVME_ATOMIC_BLOCK_SIZE_MASK) != 0
            || (data.len() & NVME_ATOMIC_BLOCK_SIZE_MASK) != 0
        {
            panic!("unaligned NVMe access: addr={} len={}", address, data.len());
        }
        for offset in (0..data.len()).step_by(NVME_ATOMIC_BLOCK_SIZE) {
            self.unpersisted_content.push(NVMeStore {
                address: address + offset,
                data: data[offset..(offset + NVME_ATOMIC_BLOCK_SIZE)].to_vec(),
            });
        }
    }

    pub fn flush(&mut self) {
        for store in self.unpersisted_content.drain(..) {
            self.persisted_content[store.address_range()].copy_from_slice(store.data.as_slice());
        }
    }
}

use core::ops::Range;
use std::usize;

use itertools::Itertools;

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

    pub fn generate_nothing_persisted_data(&self) -> Vec<u8> {
        self.persisted_content.clone()
    }

    pub fn generate_everything_persisted_data(&self) -> Vec<u8> {
        let mut img: Vec<u8> = self.persisted_content.clone();
        for store in self.unpersisted_content.iter() {
            img[store.address_range()].copy_from_slice(store.data.as_slice());
        }
        img
    }

    pub fn generate_random_data(&self, rng: &mut fastrand::Rng) -> Vec<Vec<u8>> {
        let mut img: Vec<u8> = vec![0u8; self.persisted_content.len()];
        let mut data = Vec::new();

        if self.unpersisted_content.is_empty() {
            return data;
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
                data.push(img.clone());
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
                    data.push(img.clone());
                }
            }
        }
        data
    }

    pub fn write(&mut self, address: usize, data: &Vec<u8>) {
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

    pub fn get_hash(&self) -> blake3::Hash {
        let mut hasher = blake3::Hasher::new();
        hasher.update(&self.persisted_content);
        hasher.finalize()
    }

    pub fn get_unpersisted_content_addr(&self) -> Vec<usize> {
        let mut unpersisted_address = Vec::new();
        for store in &self.unpersisted_content {
            unpersisted_address.push(store.address);
        }
        unpersisted_address
    }
}

//! Последние прочитанные блоки метаданных тома в порядке от свежего к давнему.

use alloc::{collections::VecDeque, rc::Rc};
use core::cell::RefCell;

pub(crate) const METADATA_CACHE_BLOCKS: usize = 64;

pub(crate) struct BlockCache {
    blocks: RefCell<VecDeque<(u64, Rc<[u8]>)>>,
}

impl BlockCache {
    pub(crate) fn new() -> Self {
        Self {
            blocks: RefCell::new(VecDeque::with_capacity(METADATA_CACHE_BLOCKS)),
        }
    }

    pub(crate) fn get(&self, block: u64) -> Option<Rc<[u8]>> {
        let mut blocks = self.blocks.borrow_mut();
        let index = blocks.iter().position(|(number, _)| *number == block)?;
        let entry = blocks.remove(index)?;

        let bytes = Rc::clone(&entry.1);
        blocks.push_front(entry);

        Some(bytes)
    }

    pub(crate) fn insert(&self, block: u64, bytes: Rc<[u8]>) {
        let mut blocks = self.blocks.borrow_mut();
        blocks.retain(|(number, _)| *number != block);

        if blocks.len() == METADATA_CACHE_BLOCKS {
            blocks.pop_back();
        }

        blocks.push_front((block, bytes));
    }
}

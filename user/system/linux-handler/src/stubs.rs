//! Область заглушек образа и замена мест вызова.
//!
//! Область лежит сразу за образом программы. Гость исполняет её через отображение без записи,
//! обработчик пишет заглушки через второе отображение того же региона. В начале области лежит
//! слово с адресом входа обработчика, за ним на местах, кратных размеру заглушки, идут
//! заглушки. Выданная заглушка не возвращается.
//!
//! [`replace`] ставит на место вызова перед адресом возврата переход в заглушку этого места.
//! Место вне исполняемых сегментов образа, место вне досягаемости заглушки и место без свободной
//! заглушки остаются как есть.
#![allow(unsafe_code)]

use alloc::{sync::Arc, vec::Vec};

use ::linux_process::{
    Access, STUB_BYTES, STUB_WORDS, SUPERVISOR_CALL, branch, branch_target, call_stub,
};
use io::MemoryRange;
use kernel_objects::{Mapping, MemoryRegion, Resource};
use runtime::{MemoryAccess, UserMemFlags, memory_create_virtual, memory_map_at};

use crate::{
    arch,
    layout::{self, Backing, Layout, PAGE_BYTES, Pages},
};

pub(crate) const AREA_BYTES: u64 = 64 * 1024;

const INSTRUCTION_BYTES: u64 = 4;

pub(crate) struct Text {
    pub(crate) pages: Pages,
    pub(crate) region: Arc<MemoryRegion>,
}

pub(crate) struct Stubs {
    code: Pages,
    writer: Mapping,
    used: u64,
    texts: Vec<Text>,
}

struct Site {
    address: u64,
    text_offset: u64,
    text_bytes: u64,
    region: Arc<MemoryRegion>,
}

impl Stubs {
    pub(crate) fn create(resource: &Resource, code: Pages, texts: Vec<Text>) -> Option<Self> {
        let region = memory_create_virtual(
            resource.as_raw(),
            code.size().get(),
            MemoryAccess::RWX.raw(),
            0,
        )
        .ok()?;
        let region = MemoryRegion::from(region);
        if memory_map_at(region.as_raw(), code, UserMemFlags::ReadExecute.raw()) < 0 {
            return None;
        }
        let writer = Mapping::new(region, code.size().get(), UserMemFlags::ReadWrite).ok()?;
        // SAFETY: отображение на запись только что создано, длиннее слова и выровнено по
        // странице. Другой код на него не ссылается.
        unsafe { (writer.va() as *mut u64).write(arch::call_entry_address()) };

        Some(Self {
            code,
            writer,
            used: 0,
            texts,
        })
    }

    fn next(&self) -> Option<u64> {
        let offset = self.used.checked_add(1)?.checked_mul(STUB_BYTES)?;
        let stub = self.code.start().get().checked_add(offset)?;
        let end = stub.checked_add(STUB_BYTES)?;

        (end <= self.code.end().get()).then_some(stub)
    }

    fn write(&mut self, stub: u64, words: [u32; STUB_WORDS]) {
        let offset = stub - self.code.start().get();
        // SAFETY: `next` выдал заглушку внутри области, отображение на запись покрывает область
        // целиком, и заглушку до замены места никто не исполняет.
        unsafe {
            ((self.writer.va() + offset) as *mut [u32; STUB_WORDS]).write(words);
        }
        arch::flush_instructions(stub, STUB_BYTES);
        self.used += 1;
    }
}

pub(crate) fn replace(return_address: u64) {
    let _ = layout::with(|layout| {
        let site = site(layout, return_address)?;
        let stub = layout.stubs.next()?;
        let words = call_stub(stub, site.address, layout.stubs.code.start().get())?;
        let jump = branch(site.address, stub)?;
        // Сегмент остаётся у гостя без записи. Второе отображение снимается в конце замены.
        let writer = Mapping::new(&*site.region, site.text_bytes, UserMemFlags::ReadWrite).ok()?;

        layout.stubs.write(stub, words);
        // SAFETY: место лежит внутри сегмента по `site`, отображение покрывает сегмент целиком.
        // Запись одного выровненного слова атомарна для потока гостя на этом месте.
        unsafe {
            ((writer.va() + site.text_offset) as *mut u32).write_volatile(jump);
        }
        arch::flush_instructions(site.address, INSTRUCTION_BYTES);

        Some(())
    });
}

pub(crate) fn site_of(stub: u64) -> Option<u64> {
    const RETURN_BRANCH: u64 = STUB_BYTES - INSTRUCTION_BYTES;

    layout::with(|layout| {
        let stubs = &layout.stubs;
        let offset = stub.checked_sub(stubs.code.start().get())?;
        if !offset.is_multiple_of(STUB_BYTES) || !(1..=stubs.used).contains(&(offset / STUB_BYTES))
        {
            return None;
        }
        let return_branch = stub + RETURN_BRANCH;
        // SAFETY: заглушка выдана и записана целиком, область отображена гостю на чтение до
        // конца процесса.
        let word = unsafe { (return_branch as *const u32).read() };

        branch_target(return_branch, word)?.checked_sub(INSTRUCTION_BYTES)
    })
    .flatten()
}

fn site(layout: &Layout, return_address: u64) -> Option<Site> {
    let address = return_address.checked_sub(INSTRUCTION_BYTES)?;
    let page = MemoryRange::new(
        syscall::PageAlignedU64::new(address - address % PAGE_BYTES)?,
        core::num::NonZeroU64::new(PAGE_BYTES)?,
    )?;
    let text = layout
        .stubs
        .texts
        .iter()
        .find(|text| text.pages.contains_range(&page))?;
    // Гость мог сменить права страницы либо положить на её адрес свою память.
    let [part] = layout.table.covering(page).ok()?.try_into().ok()?;
    let Backing::Region { handle } = &part.backing else {
        return None;
    };
    if part.access != Access::ReadExecute || !Arc::ptr_eq(handle, &text.region) {
        return None;
    }
    // SAFETY: таблица раскладки подтвердила, что страница места отображена на чтение и
    // исполнение, а адрес места кратен слову: это адрес возврата исключения минус инструкция.
    let word = unsafe { (address as *const u32).read_volatile() };

    (word == SUPERVISOR_CALL).then(|| Site {
        address,
        text_offset: address - text.pages.start().get(),
        text_bytes: text.pages.size().get(),
        region: text.region.clone(),
    })
}

//! Перечисление и позиция каталога гостя в формате `linux_dirent64`.

use alloc::string::String;

use ::linux_process::{Dirent, DirentKind};
use filesystem_abi::{NodeInfo, NodeKind};
use filesystem_client::{FileSystemEnvironment, Listing};
use posix::Errno;
use runtime::Mutex;

use crate::descriptors::Status;

pub(crate) struct Directory {
    walk: Mutex<Walk>,
    status: Status,
}

struct Walk {
    listing: Listing<FileSystemEnvironment>,
    pending: Option<Pending>,
    issued: u64,
}

struct Pending {
    name: String,
    kind: NodeKind,
}

impl Directory {
    pub(crate) fn new(listing: Listing<FileSystemEnvironment>, status: Status) -> Self {
        Self {
            walk: Mutex::new(Walk {
                listing,
                pending: None,
                issued: 0,
            }),
            status,
        }
    }

    pub(crate) const fn status(&self) -> Status {
        self.status
    }

    pub(crate) fn metadata(&self) -> Result<NodeInfo, Errno> {
        Ok(self.walk.lock().listing.metadata()?)
    }

    pub(crate) fn read_entries(&self, buffer: &mut [u8]) -> Result<usize, Errno> {
        self.walk.lock().fill(buffer)
    }

    pub(crate) fn position(&self) -> u64 {
        self.walk.lock().issued
    }

    pub(crate) fn seek(&self, skip: u64) -> Result<(), Errno> {
        self.walk.lock().seek(skip)
    }
}

impl Walk {
    fn fill(&mut self, buffer: &mut [u8]) -> Result<usize, Errno> {
        let Self {
            listing,
            pending,
            issued,
        } = self;
        let mut written = 0;
        loop {
            let from_pending = pending.is_some();
            let (kind, name) = match pending.as_ref() {
                Some(pending) => (pending.kind, pending.name.as_str()),
                None => match listing.next_entry() {
                    Ok(Some(entry)) => (entry.kind, entry.name),
                    Ok(None) => break,
                    // Отказ после уложенных записей повторится следующим вызовом.
                    Err(_) if written > 0 => break,
                    Err(failure) => return Err(failure.into()),
                },
            };
            let number = issued.saturating_add(1);
            let record = Dirent {
                inode: number,
                offset: number,
                kind: match kind {
                    NodeKind::File => DirentKind::File,
                    NodeKind::Directory => DirentKind::Directory,
                },
                name: name.as_bytes(),
            };
            let Some(length) = buffer
                .get_mut(written..)
                .and_then(|rest| record.write(rest))
            else {
                if !from_pending {
                    *pending = Some(Pending {
                        name: String::from(name),
                        kind,
                    });
                }
                break;
            };

            written += length;
            *issued = number;
            *pending = None;
        }
        if written == 0 && pending.is_some() {
            return Err(Errno::InvalidArgument);
        }

        Ok(written)
    }

    fn seek(&mut self, skip: u64) -> Result<(), Errno> {
        self.listing.rewind();
        self.pending = None;
        self.issued = 0;
        while self.issued < skip {
            if self.listing.next_entry()?.is_none() {
                break;
            }
            self.issued += 1;
        }

        Ok(())
    }
}

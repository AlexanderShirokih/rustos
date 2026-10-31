//! Сессия владеет управляющим клиентом, обменом, отображением зарегистрированного региона и
//! отображением содержимого узла.
//!
//! Чтение копирует байты из отображения содержимого без сервера, пока слот узла подтверждает
//! размер и поколение хранилища до и после копии. Иначе чтение идёт через обмен.

use core::{
    cell::RefCell,
    sync::atomic::{Ordering, fence},
};

use filesystem_abi::{
    APPEND_OFFSET, Content, DirCursor, IO_TRANSFER_MAX, IoPhase, IoRecord, Listed, NodeDescriptor,
    Written, file_system, fits_scratch,
    node_slot::{self, GENERATION, NodeState, SEQ, SIZE},
    scratch_room,
};
use ipc::{Timeout, wire::IpcError};
use syscall::kind;

use crate::{
    environment::{Environment, IoContext, SharedRegion},
    error::{Failure, Result},
};

pub(crate) struct Session<E: Environment> {
    client: file_system::Client<E::Transport>,
    io: RefCell<State<E>>,
    wait: Timeout,
}

const DIRECT_ATTEMPTS: usize = 2;

struct State<E: Environment> {
    context: E::Io,
    binding: Option<(u64, E::Region)>,
    content: Option<Held<E>>,
    asked: Asked,
    sequence: u64,
    failed: bool,
}

struct Held<E: Environment> {
    fd: NodeDescriptor,
    generation: u64,
    region: E::Region,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Asked {
    Nothing,
    AtOpen,
    Generation(u64),
}

enum Attempt {
    Done(usize),
    Stale(u64),
    Exchange,
}

struct Opening {
    seq_word: usize,
    seq: u64,
    state: NodeState,
}

impl<E: Environment> Session<E> {
    pub(crate) fn establish(
        environment: &E,
        session: ipc::wire::Session<file_system::Protocol, E::Handle<syscall::kind::Port>>,
        wait: Timeout,
    ) -> Result<Self> {
        let transport = environment.connect(session)?;
        Ok(Self {
            client: file_system::Client::new(transport).with_wait(wait),
            io: RefCell::new(State {
                context: environment.io(),
                binding: None,
                content: None,
                asked: Asked::Nothing,
                sequence: 0,
                failed: false,
            }),
            wait,
        })
    }

    pub(crate) fn client(&self) -> &file_system::Client<E::Transport> {
        &self.client
    }

    pub(crate) fn adopt(
        &self,
        fd: NodeDescriptor,
        content: Option<Content<E::Handle<kind::MemoryRegion>>>,
        size: u64,
    ) {
        let Ok(mut state) = self.io.try_borrow_mut() else {
            return;
        };
        match content {
            Some(content) => state.adopt(fd, content),
            // Открытие непустого файла с запросом содержимого запросило его текущее поколение.
            None if size != 0 => state.asked = Asked::AtOpen,
            None => {}
        }
    }

    pub(crate) fn read(&self, fd: NodeDescriptor, offset: u64, dst: &mut [u8]) -> Result<usize> {
        if let Some(count) = self.direct(fd, offset, dst) {
            return Ok(count);
        }

        let request = Self::request(IoPhase::Read, fd, offset, dst.len());
        let completed = if fits_scratch(dst.len()) {
            self.staged(request, &[], dst)?
        } else {
            self.transfer(request, false, |region, start, count| {
                region.read_at(start, dst.get_mut(..count).ok_or(IpcError::InvalidValue)?)?;
                Ok(())
            })?
        };
        Ok(usize::try_from(completed.result?).map_err(|_| IpcError::InvalidValue)?)
    }

    pub(crate) fn write(&self, fd: NodeDescriptor, offset: u64, src: &[u8]) -> Result<Written> {
        let request = Self::request(IoPhase::Write, fd, offset, src.len());
        let completed = if fits_scratch(src.len()) {
            self.staged(request, src, &mut [])
        } else {
            self.transfer(request, true, |region, start, count| {
                region.write_at(start, src.get(..count).ok_or(IpcError::InvalidValue)?)?;
                Ok(())
            })
        };
        // Хранилище заменяет и запись, завершённая отказом.
        let end = completed
            .as_ref()
            .ok()
            .and_then(|done| done.result.as_ref().ok().map(|count| (done.offset, *count)))
            .map_or(u64::MAX, |(offset, count)| {
                offset.saturating_add(u64::from(count))
            });
        self.release_stale(fd, end);
        let completed = completed?;

        Ok(Written {
            count: completed.result?,
            offset: completed.offset,
        })
    }

    pub(crate) fn release_stale(&self, fd: NodeDescriptor, end: u64) {
        // Своя операция заменяет хранилище, только выходя за его ёмкость, то есть за отображение.
        let outgrown = self.io.try_borrow().is_ok_and(|state| {
            state.content.as_ref().is_some_and(|held| {
                held.fd == fd && u64::try_from(held.region.size()).is_ok_and(|size| end > size)
            })
        });
        if outgrown {
            self.published(fd);
        }
    }

    pub(crate) fn published_size(&self, fd: NodeDescriptor) -> Option<u64> {
        self.published(fd).map(|published| published.size)
    }

    pub(crate) fn list(
        &self,
        fd: NodeDescriptor,
        cursor: DirCursor,
        dst: &mut [u8],
    ) -> Result<(Listed, usize)> {
        let room = scratch_room(dst.len());
        let request = Self::request(IoPhase::List, fd, u64::from(cursor.raw()), room);
        let completed = self.staged(request, &[], dst)?;
        let count = usize::try_from(completed.result?).map_err(|_| IpcError::InvalidValue)?;
        Ok((completed.listed, count))
    }

    fn published(&self, fd: NodeDescriptor) -> Option<NodeState> {
        let mut state = self.io.try_borrow_mut().ok()?;
        if state.failed {
            return None;
        }

        let loaded = steady_state::<E>(&mut state.context, &self.client, fd);
        state.settle(&loaded);
        let published = loaded.ok().flatten()?;
        // Устаревшее содержимое снимается при первом расхождении поколений.
        if state
            .content
            .as_ref()
            .is_some_and(|held| held.fd == fd && held.generation != published.generation)
        {
            state.content = None;
        }

        Some(published)
    }

    fn direct(&self, fd: NodeDescriptor, offset: u64, dst: &mut [u8]) -> Option<usize> {
        let mut state = self.io.try_borrow_mut().ok()?;
        if state.failed {
            return None;
        }

        for tried in 0..DIRECT_ATTEMPTS {
            let attempt = attempt::<E>(&mut state, &self.client, fd, offset, dst);
            state.settle(&attempt);
            match attempt.ok()? {
                Attempt::Done(count) => return Some(count),
                Attempt::Exchange => return None,
                Attempt::Stale(generation) => {
                    // Отображение прежнего хранилища снимается до запроса нового.
                    state.content = None;
                    if tried != 0 || generation == 0 || state.asked == Asked::Generation(generation)
                    {
                        return None;
                    }

                    state.asked = Asked::Generation(generation);
                    let taken = self.client.take_content(fd).wait().map_err(Failure::from);
                    state.settle(&taken);
                    state.adopt(fd, taken.ok()?);
                }
            }
        }

        None
    }

    fn request(phase: IoPhase, fd: NodeDescriptor, offset: u64, len: usize) -> IoRecord {
        let size = u32::try_from(len).unwrap_or(u32::MAX).min(IO_TRANSFER_MAX);
        IoRecord::request(0, phase, fd, offset, size)
    }

    fn transfer(
        &self,
        request: IoRecord,
        writable: bool,
        copy: impl FnOnce(&E::Region, usize, usize) -> Result<()>,
    ) -> Result<IoRecord> {
        self.operate(request, |state, request| {
            state.transfer(&self.client, request, self.wait, writable, copy)
        })
    }

    fn staged(&self, request: IoRecord, src: &[u8], dst: &mut [u8]) -> Result<IoRecord> {
        self.operate(request, |state, request| {
            staged::<E>(
                &mut state.context,
                &self.client,
                request,
                self.wait,
                src,
                dst,
            )
        })
    }

    fn operate(
        &self,
        mut request: IoRecord,
        run: impl FnOnce(&mut State<E>, IoRecord) -> Result<IoRecord>,
    ) -> Result<IoRecord> {
        let mut state = self
            .io
            .try_borrow_mut()
            .map_err(|_| IpcError::ResourceExhausted)?;
        if state.failed {
            return Err(IpcError::PeerClosed.into());
        }

        state.sequence = state
            .sequence
            .checked_add(1)
            .ok_or(IpcError::ResourceExhausted)?;
        request.id = state.sequence;

        let outcome = run(&mut state, request);
        state.settle(&outcome);

        outcome
    }
}

impl<E: Environment> State<E> {
    fn settle<T>(&mut self, outcome: &Result<T>) {
        if matches!(outcome, Err(Failure::Transport(_))) {
            self.failed = true;
            self.binding = None;
            self.content = None;
        }
    }

    fn adopt(&mut self, fd: NodeDescriptor, content: Content<E::Handle<kind::MemoryRegion>>) {
        // Отказ отображения оставляет узел на обмене до следующего поколения.
        self.asked = Asked::Generation(content.generation);
        self.content = self
            .context
            .map(content.region, false)
            .ok()
            .map(|region| Held {
                fd,
                generation: content.generation,
                region,
            });
    }

    fn transfer(
        &mut self,
        client: &file_system::Client<E::Transport>,
        request: IoRecord,
        wait: Timeout,
        writable: bool,
        copy: impl FnOnce(&E::Region, usize, usize) -> Result<()>,
    ) -> Result<IoRecord> {
        let mut ready = exchange::<E>(&mut self.context, client, request, wait)?;

        if ready.phase == IoPhase::Register {
            // Прежнее поколение освобождает свой VA до отображения нового.
            self.binding = None;

            let mapped = client
                .take_io_region(ready.region)
                .wait()
                .map_err(Failure::from)
                .and_then(|cap| self.context.map(cap, ready.writable).map_err(Failure::from));

            match mapped {
                Ok(region) => self.binding = Some((ready.region, region)),
                Err(error) => {
                    let mut abort = ready;
                    abort.phase = IoPhase::Abort;
                    exchange::<E>(&mut self.context, client, abort, wait)?;
                    return Err(error);
                }
            }

            ready.phase = IoPhase::Registered;
            ready = exchange::<E>(&mut self.context, client, ready, wait)?;
        }

        if ready.phase == IoPhase::Done {
            if ready.result? != 0 {
                return Err(IpcError::InvalidValue.into());
            }

            return Ok(ready);
        }

        if ready.phase != IoPhase::Ready {
            return Err(IpcError::InvalidValue.into());
        }

        let transfer: Result<usize> = (|| {
            let count = usize::try_from(ready.result?).map_err(|_| IpcError::InvalidValue)?;
            let start = usize::try_from(ready.start).map_err(|_| IpcError::InvalidValue)?;
            let (generation, region) = self.binding.as_ref().ok_or(IpcError::InvalidValue)?;
            if (request.offset != APPEND_OFFSET && ready.offset != request.offset)
                || ready
                    .offset
                    .checked_add(u64::try_from(count).map_err(|_| IpcError::InvalidValue)?)
                    .is_none()
                || (writable && !ready.writable)
                || *generation != ready.region
                || ready.region == 0
                || count > request.size as usize
                || start
                    .checked_add(count)
                    .is_none_or(|end| end > region.size())
            {
                return Err(IpcError::InvalidValue.into());
            }

            if writable {
                // Сервер сделал seq слота нечётным до Ready, и запись в окно идёт после него.
                fence(Ordering::Release);
            }
            copy(region, start, count)?;
            Ok(count)
        })();

        let mut finish = ready;
        if let Ok(count) = transfer {
            finish.phase = IoPhase::Finish;
            finish.size = u32::try_from(count).map_err(|_| IpcError::InvalidValue)?;
        } else {
            finish.phase = IoPhase::Abort;
            finish.size = 0;
        }

        let done = exchange::<E>(&mut self.context, client, finish, wait)?;
        if done.phase != IoPhase::Done {
            return Err(IpcError::InvalidValue.into());
        }

        transfer?;
        if done.result? != finish.size
            || done.region != finish.region
            || done.offset != finish.offset
        {
            return Err(IpcError::InvalidValue.into());
        }

        Ok(done)
    }
}

/// Операция `request` через scratch сессии за один обмен: `src` ложится в scratch до запроса,
/// перенесённые байты чтения и перечисления копируются в `dst`.
pub fn staged<E: Environment>(
    context: &mut E::Io,
    client: &file_system::Client<E::Transport>,
    mut request: IoRecord,
    wait: Timeout,
    src: &[u8],
    dst: &mut [u8],
) -> Result<IoRecord> {
    request.scratch = true;
    context.scratch(client)?.write_at(0, src)?;

    let done = exchange::<E>(context, client, request, wait)?;
    if done.phase != IoPhase::Done {
        return Err(IpcError::InvalidValue.into());
    }

    let count = usize::try_from(done.result?).map_err(|_| IpcError::InvalidValue)?;
    if count > request.size as usize {
        return Err(IpcError::InvalidValue.into());
    }

    if request.phase != IoPhase::Write {
        let received = dst.get_mut(..count).ok_or(IpcError::InvalidValue)?;
        context.scratch(client)?.read_at(0, received)?;
    }

    Ok(done)
}

fn steady_state<E: Environment>(
    context: &mut E::Io,
    client: &file_system::Client<E::Transport>,
    fd: NodeDescriptor,
) -> Result<Option<NodeState>> {
    let Some(opening) = opening::<E>(context, client, fd)? else {
        return Ok(None);
    };

    Ok(steady::<E>(context, client, &opening)?.then_some(opening.state))
}

fn attempt<E: Environment>(
    state: &mut State<E>,
    client: &file_system::Client<E::Transport>,
    fd: NodeDescriptor,
    offset: u64,
    dst: &mut [u8],
) -> Result<Attempt> {
    let Some(opening) = opening::<E>(&mut state.context, client, fd)? else {
        return Ok(Attempt::Exchange);
    };
    // Поколение живого узла только растёт, поэтому несовпадение значит устаревшее содержимое.
    let generation = opening.state.generation;
    let held = match &state.content {
        Some(held) if held.fd != fd => return Ok(Attempt::Exchange),
        Some(held) if held.generation == generation => held,
        None if generation == 0
            || opening.state.size == 0
            || state.asked == Asked::Generation(generation) =>
        {
            return Ok(Attempt::Exchange);
        }
        None if state.asked == Asked::AtOpen => {
            state.asked = Asked::Generation(generation);
            return Ok(Attempt::Exchange);
        }
        Some(_) | None => return Ok(Attempt::Stale(generation)),
    };

    let left = opening.state.size.saturating_sub(offset);
    let count = usize::try_from(left).unwrap_or(usize::MAX).min(dst.len());
    // Размер за отображением бывает у рваного размера, и чтение уходит в обмен.
    let start = usize::try_from(offset).ok().filter(|start| {
        start
            .checked_add(count)
            .is_some_and(|end| end <= held.region.size())
    });
    let (Some(start), Some(target)) = (start, dst.get_mut(..count)) else {
        return Ok(Attempt::Exchange);
    };
    if held.region.read_at(start, target).is_err() {
        return Ok(Attempt::Exchange);
    }

    Ok(if steady::<E>(&mut state.context, client, &opening)? {
        Attempt::Done(count)
    } else {
        Attempt::Exchange
    })
}

fn opening<E: Environment>(
    context: &mut E::Io,
    client: &file_system::Client<E::Transport>,
    fd: NodeDescriptor,
) -> Result<Option<Opening>> {
    let word = |field| node_slot::word(fd.slot(), field);
    let (Some(seq_word), Some(size_word), Some(generation_word)) =
        (word(SEQ), word(SIZE), word(GENERATION))
    else {
        return Ok(None);
    };
    // Нулевой seq у неопубликованного слота, нечётный у открытой скобки сервера.
    let seq = context.load_slot_word(client, seq_word)?;
    let Some(seq) = seq.filter(|seq| *seq != 0 && seq.is_multiple_of(2)) else {
        return Ok(None);
    };
    fence(Ordering::Acquire);
    let size = context.load_slot_word(client, size_word)?;
    let generation = context.load_slot_word(client, generation_word)?;
    let (Some(size), Some(generation)) = (size, generation) else {
        return Ok(None);
    };

    Ok(Some(Opening {
        seq_word,
        seq,
        state: NodeState { size, generation },
    }))
}

fn steady<E: Environment>(
    context: &mut E::Io,
    client: &file_system::Client<E::Transport>,
    opening: &Opening,
) -> Result<bool> {
    fence(Ordering::Acquire);
    let end = context.load_slot_word(client, opening.seq_word)?;

    Ok(end == Some(opening.seq))
}

fn exchange<E: Environment>(
    context: &mut E::Io,
    client: &file_system::Client<E::Transport>,
    request: IoRecord,
    wait: Timeout,
) -> Result<IoRecord> {
    let response = context.exchange(client, request, wait)?;
    if response.id != request.id || response.fd != request.fd {
        return Err(IpcError::InvalidValue.into());
    }

    Ok(response)
}

//! Публикация слотов состояния открытых узлов и скобка операции, меняющей узел.
//!
//! Скобка открывается под замком узла и закрывается до его освобождения. Закрытие публикует
//! размер и хранилище узла, перечитанные у бекенда, и слот получает состояние после операции при
//! любом её исходе. Публикация ждёт бекенд вне состояния тома. Если за время ожидания узел
//! открыл новую скобку, публикация пропускается. Состояние после новой скобки публикует её
//! закрытие.

use alloc::rc::Rc;

use filesystem::{ClientId, FileSystemBackend, NodeId, Reader};
use filesystem_abi::{
    FileSystemError,
    node_slot::{NodeSlotWriter, NodeState},
};

use crate::{server::Shared, service::FileSystemState, store::StoreTable};

pub(crate) struct Bracket<B: FileSystemBackend + 'static> {
    shared: Rc<Shared<B>>,
    volume: usize,
    node: NodeId,
}

impl<B: FileSystemBackend + 'static> Bracket<B> {
    pub(crate) fn open(
        shared: &Rc<Shared<B>>,
        volume: usize,
        node: NodeId,
    ) -> Result<Self, FileSystemError> {
        shared.with_state(volume, |state| {
            let seq = state.slots.begin(node)?;
            begin(state, seq, state.slots.readers(node));
            Ok(())
        })?;

        Ok(Self {
            shared: shared.clone(),
            volume,
            node,
        })
    }
}

impl<B: FileSystemBackend + 'static> Drop for Bracket<B> {
    fn drop(&mut self) {
        // Страж объявлен после стража замка узла и уничтожается вне `Shared::with_state`.
        // Бекенд в памяти отвечает без ожидания, и задача публикует состояние до освобождения
        // замка.
        let Ok(seq) = self
            .shared
            .with_state(self.volume, |state| Ok(state.slots.end(self.node)))
        else {
            return;
        };
        self.shared.spawn(publish(
            self.shared.clone(),
            self.volume,
            self.node,
            seq,
            None,
        ));
    }
}

pub(crate) fn begin<B>(state: &FileSystemState<B>, seq: u64, readers: &[Reader]) {
    if seq.is_multiple_of(2) {
        return;
    }

    for reader in readers {
        if let Some(slots) = slots_of(state, reader.client) {
            slots.begin(reader.slot, seq);
        }
    }
}

pub(crate) async fn publish<B: FileSystemBackend + 'static>(
    shared: Rc<Shared<B>>,
    volume: usize,
    node: NodeId,
    seq: u64,
    only: Option<Reader>,
) {
    if !seq.is_multiple_of(2) {
        return;
    }

    let Ok((backend, stores)) = shared.parts(volume) else {
        return;
    };
    let published = node_state(&*backend, &stores, node).await;
    let _ = shared.with_state(volume, |state| {
        if state.slots.seq(node) != Some(seq) {
            return Ok(());
        }

        for reader in state.slots.readers(node) {
            if only.is_some_and(|only| only != *reader) {
                continue;
            }
            let Some(slots) = slots_of(state, reader.client) else {
                continue;
            };
            match published {
                Ok(node) => slots.publish(reader.slot, seq, node),
                // Снятая публикация отправляет читателя к серверу.
                Err(_) => slots.clear(reader.slot),
            }
        }
        Ok(())
    });
}

pub(crate) fn slots_of<B>(
    state: &FileSystemState<B>,
    client: ClientId,
) -> Option<NodeSlotWriter<'_>> {
    state
        .sessions
        .get(client)?
        .attachment()
        .io
        .as_ref()
        .map(|exchange| exchange.slots())
}

async fn node_state<B: FileSystemBackend>(
    backend: &B,
    stores: &StoreTable,
    node: NodeId,
) -> Result<NodeState, FileSystemError> {
    let size = backend.metadata(node).await?.size;
    let generation = if backend.is_pinned(node).await? {
        0
    } else {
        match backend.read_window(node).await {
            Ok(window) => stores.generation(window.store)?,
            // Окна хранилища нет у пустого файла и у файла, который читается только через
            // сервер.
            Err(FileSystemError::NotSupported) => 0,
            Err(error) => return Err(error),
        }
    };

    Ok(NodeState { size, generation })
}

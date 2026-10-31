//! Публикация слотов состояния открытых узлов и скобка операции, меняющей узел.
//!
//! Скобка открывается под замком узла и закрывается до его освобождения. Закрытие публикует
//! размер и хранилище узла, перечитанные у бекенда, и слот получает состояние после операции при
//! любом её исходе.

use alloc::rc::Rc;

use filesystem::{ClientId, NodeId, Reader};
use filesystem_abi::{
    FileSystemError,
    node_slot::{NodeSlotWriter, NodeState},
};

use crate::{server::Shared, service::FileSystemState};

pub(crate) struct Bracket {
    shared: Rc<Shared>,
    volume: usize,
    node: NodeId,
}

impl Bracket {
    pub(crate) fn open(
        shared: &Rc<Shared>,
        volume: usize,
        node: NodeId,
    ) -> Result<Self, FileSystemError> {
        shared.with_state(volume, |state| {
            let seq = state.slots.begin(node)?;
            show(state, node, seq, state.slots.readers(node));
            Ok(())
        })?;

        Ok(Self {
            shared: shared.clone(),
            volume,
            node,
        })
    }
}

impl Drop for Bracket {
    fn drop(&mut self) {
        // Страж объявлен после стража замка узла и уничтожается вне `Shared::with_state`.
        let _ = self.shared.with_state(self.volume, |state| {
            let seq = state.slots.end(self.node);
            show(state, self.node, seq, state.slots.readers(self.node));
            Ok(())
        });
    }
}

pub(crate) fn show(state: &FileSystemState, node: NodeId, seq: u64, readers: &[Reader]) {
    let published = seq.is_multiple_of(2).then(|| node_state(state, node));
    for reader in readers {
        let Some(slots) = slots_of(state, reader.client) else {
            continue;
        };
        match published {
            None => slots.begin(reader.slot, seq),
            Some(Ok(node)) => slots.publish(reader.slot, seq, node),
            // Снятая публикация отправляет читателя к серверу.
            Some(Err(_)) => slots.clear(reader.slot),
        }
    }
}

pub(crate) fn slots_of(state: &FileSystemState, client: ClientId) -> Option<NodeSlotWriter<'_>> {
    state
        .sessions
        .get(client)?
        .attachment()
        .io
        .as_ref()
        .map(|exchange| exchange.slots())
}

fn node_state(state: &FileSystemState, node: NodeId) -> Result<NodeState, FileSystemError> {
    let size = state.backend.metadata(node)?.size;
    let generation = if state.backend.is_pinned(node)? {
        0
    } else {
        match state.backend.read_window(node) {
            Ok(window) => state.stores.generation(window.store)?,
            // Пустой файл без хранилища.
            Err(FileSystemError::NotSupported) => 0,
            Err(error) => return Err(error),
        }
    };

    Ok(NodeState { size, generation })
}

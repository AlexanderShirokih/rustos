//! Обратный индекс читателей узла и счётчик `seq` его слотов состояния.
//!
//! Запись узла хранится, пока у узла есть читатель либо открыта скобка изменяющей операции.
//! Чётный `seq` значит опубликованное состояние, нечётный - открытую скобку.

use alloc::{collections::BTreeMap, vec::Vec};

use filesystem_abi::FileSystemError;

use crate::{node::NodeId, session::ClientId};

const FIRST_SEQ: u64 = 2;

/// Читатели узлов и `seq` их слотов.
#[derive(Default)]
pub struct SlotIndex {
    nodes: BTreeMap<NodeId, NodeSlots>,
}

/// Читатель узла.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reader {
    /// Сессия читателя.
    pub client: ClientId,
    /// Номер слота дескриптора в сессии.
    pub slot: u32,
}

/// Слот сессии вместе с узлом и его текущим `seq`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientSlot {
    /// Узел дескриптора.
    pub node: NodeId,
    /// Номер слота дескриптора в сессии.
    pub slot: u32,
    /// Текущий `seq` узла.
    pub seq: u64,
}

struct NodeSlots {
    seq: u64,
    readers: Vec<Reader>,
}

impl SlotIndex {
    pub const fn new() -> Self {
        Self {
            nodes: BTreeMap::new(),
        }
    }

    /// Добавляет читателя `slot` сессии `client` к узлу и возвращает текущий `seq` узла.
    pub fn attach(
        &mut self,
        node: NodeId,
        client: ClientId,
        slot: u32,
    ) -> Result<u64, FileSystemError> {
        let entry = self.nodes.entry(node).or_insert_with(NodeSlots::new);
        entry
            .readers
            .try_reserve(1)
            .map_err(|_| FileSystemError::NoSpace)?;
        entry.readers.push(Reader { client, slot });

        Ok(entry.seq)
    }

    /// Снимает читателя `slot` сессии `client` с узла.
    pub fn detach(&mut self, node: NodeId, client: ClientId, slot: u32) {
        if let Some(entry) = self.nodes.get_mut(&node) {
            entry
                .readers
                .retain(|&reader| reader != Reader { client, slot });
            if entry.is_idle() {
                self.nodes.remove(&node);
            }
        }
    }

    /// Снимает все слоты сессии `client`.
    pub fn forget(&mut self, client: ClientId) {
        self.nodes.retain(|_, entry| {
            entry.readers.retain(|reader| reader.client != client);
            !entry.is_idle()
        });
    }

    /// Слоты сессии `client`.
    pub fn of_client(&self, client: ClientId) -> impl Iterator<Item = ClientSlot> + '_ {
        self.nodes.iter().flat_map(move |(&node, entry)| {
            entry
                .readers
                .iter()
                .filter(move |reader| reader.client == client)
                .map(move |reader| ClientSlot {
                    node,
                    slot: reader.slot,
                    seq: entry.seq,
                })
        })
    }

    /// Открывает скобку узла и возвращает нечётный `seq`. Запись узла создаётся и без
    /// читателей. Повторное открытие без закрытия даёт `AlreadyExists`.
    pub fn begin(&mut self, node: NodeId) -> Result<u64, FileSystemError> {
        let entry = self.nodes.entry(node).or_insert_with(NodeSlots::new);
        if !entry.seq.is_multiple_of(2) {
            return Err(FileSystemError::AlreadyExists);
        }

        entry.seq = entry.seq.checked_add(1).ok_or(FileSystemError::NoSpace)?;

        Ok(entry.seq)
    }

    /// Закрывает скобку узла и возвращает чётный `seq`. Запись без читателей снимается. Узел без
    /// открытой скобки возвращает свой текущий `seq`, а узел вне индекса - ноль.
    pub fn end(&mut self, node: NodeId) -> u64 {
        let Some(entry) = self.nodes.get_mut(&node) else {
            return 0;
        };
        if !entry.seq.is_multiple_of(2) {
            entry.seq = entry.seq.saturating_add(1);
        }
        let seq = entry.seq;
        if entry.is_idle() {
            self.nodes.remove(&node);
        }

        seq
    }

    /// Текущий `seq` узла. Узел вне индекса - `None`.
    pub fn seq(&self, node: NodeId) -> Option<u64> {
        self.nodes.get(&node).map(|entry| entry.seq)
    }

    /// Читатели узла.
    pub fn readers(&self, node: NodeId) -> &[Reader] {
        self.nodes
            .get(&node)
            .map_or(&[], |entry| entry.readers.as_slice())
    }
}

impl NodeSlots {
    const fn new() -> Self {
        Self {
            seq: FIRST_SEQ,
            readers: Vec::new(),
        }
    }

    const fn is_idle(&self) -> bool {
        self.readers.is_empty() && self.seq.is_multiple_of(2)
    }
}

#[cfg(test)]
mod tests {
    use std::vec::Vec;

    use super::*;

    fn node(raw: u32) -> NodeId {
        NodeId::from_raw(raw)
    }

    fn client(raw: u64) -> ClientId {
        ClientId::from_raw(raw)
    }

    #[test]
    fn end_publishes_a_new_even_seq_to_every_reader_of_the_node() {
        let mut index = SlotIndex::new();
        for reader in 1..=3 {
            assert_eq!(index.attach(node(1), client(reader), 0), Ok(FIRST_SEQ));
        }
        index.attach(node(2), client(1), 1).unwrap();

        let open = index.begin(node(1)).unwrap();
        let published = index.end(node(1));

        assert_eq!(open % 2, 1);
        assert_eq!(published, open + 1);
        assert_eq!(index.readers(node(1)).len(), 3);
        let other: Vec<_> = index.of_client(client(1)).collect();
        assert!(other.contains(&ClientSlot {
            node: node(2),
            slot: 1,
            seq: FIRST_SEQ,
        }));
    }

    #[test]
    fn attach_inside_an_open_bracket_gets_an_odd_seq() {
        let mut index = SlotIndex::new();
        let open = index.begin(node(1)).unwrap();

        assert_eq!(index.attach(node(1), client(7), 3), Ok(open));
        assert_eq!(open % 2, 1);
        assert_eq!(index.end(node(1)), open + 1);
    }

    #[test]
    fn detach_and_forget_drop_readers_and_the_idle_entry() {
        let mut index = SlotIndex::new();
        index.attach(node(1), client(1), 0).unwrap();
        index.attach(node(1), client(2), 4).unwrap();
        index.attach(node(2), client(2), 5).unwrap();
        index.attach(node(3), client(1), 6).unwrap();

        index.detach(node(3), client(1), 6);
        assert!(!index.nodes.contains_key(&node(3)));
        index.detach(node(1), client(1), 0);
        assert_eq!(
            index.readers(node(1)),
            &[Reader {
                client: client(2),
                slot: 4,
            }]
        );

        index.forget(client(2));
        assert!(index.readers(node(1)).is_empty());
        assert!(index.readers(node(2)).is_empty());
        assert!(index.nodes.is_empty());
    }

    #[test]
    fn a_bracket_without_readers_keeps_its_entry_until_end() {
        let mut index = SlotIndex::new();

        let open = index.begin(node(9)).unwrap();
        assert!(index.nodes.contains_key(&node(9)));
        assert_eq!(index.begin(node(9)), Err(FileSystemError::AlreadyExists));

        assert_eq!(index.end(node(9)), open + 1);
        assert!(index.nodes.is_empty());
    }
}

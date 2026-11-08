//! Поиски `ComponentStartup`: перечисления, наблюдения и результаты поиска, их ожидание
//! `next` и учёт памяти.

use alloc::{collections::VecDeque, string::String, sync::Arc, vec::Vec};
use core::{mem::size_of, task::Waker};

use component_abi::{AttributeSet, SessionError};
use managed_component::Held;

use crate::{
    catalog::{Export, ExportKey},
    system::Records,
};

/// Пределы поиска композиции загрузочного плана.
pub const SEARCH_LIMITS: SearchLimits = SearchLimits {
    owner_states: 64,
    owner_bytes: 64 * 1024,
    total_states: 1024,
    total_bytes: 1024 * 1024,
};

/// Пределы состояния, которое rootkeeper держит по запросам `ComponentStartup`. Расход
/// относится к incarnation либо импортёру, чей запрос создал состояние. Запрос сверх предела
/// получает `SessionError::NoSpace`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchLimits {
    /// Число состояний одного владельца.
    pub owner_states: usize,
    /// Память состояний одного владельца в байтах.
    pub owner_bytes: usize,
    /// Число состояний всех владельцев.
    pub total_states: usize,
    /// Память состояний всех владельцев в байтах.
    pub total_bytes: usize,
}

pub(crate) struct Search<'a> {
    id: u64,
    pub(crate) owner: u64,
    pub(crate) requirement: String,
    pub(crate) attributes: AttributeSet,
    state: SearchState<'a>,
}

pub(crate) enum SearchState<'a> {
    Enumeration(VecDeque<Export<'a>>),
    Watch(Watch<'a>),
    Found(Export<'a>),
}

pub(crate) struct Watch<'a> {
    protocol: String,
    delivered: Vec<ExportKey<'a>>,
    waiting: Option<NextWaiter>,
}

struct NextWaiter {
    key: Arc<()>,
    waker: Option<Waker>,
}

pub(crate) enum NextReceipt<'a> {
    Enumeration { search: u64, export: Export<'a> },
    Watch { search: u64, key: ExportKey<'a> },
}

#[derive(Default)]
pub(crate) struct Searches<'a> {
    searches: Vec<Search<'a>>,
    next: u64,
}

impl SearchLimits {
    pub(crate) fn admit(self, owner: Held, total: Held, bytes: usize) -> Result<(), SessionError> {
        if owner.states >= self.owner_states || total.states >= self.total_states {
            return Err(SessionError::NoSpace);
        }

        let owner_left = self.owner_bytes.saturating_sub(owner.bytes);
        let total_left = self.total_bytes.saturating_sub(total.bytes);
        if bytes > owner_left.min(total_left) {
            return Err(SessionError::NoSpace);
        }
        Ok(())
    }
}

impl<'a> Search<'a> {
    pub(crate) const fn new(
        owner: u64,
        requirement: String,
        attributes: AttributeSet,
        state: SearchState<'a>,
    ) -> Self {
        Self {
            id: 0,
            owner,
            requirement,
            attributes,
            state,
        }
    }

    fn bytes(&self) -> usize {
        let state = match &self.state {
            SearchState::Enumeration(snapshot) => snapshot.capacity() * size_of::<Export<'_>>(),
            SearchState::Watch(watch) => {
                watch.protocol.capacity() + watch.delivered.capacity() * size_of::<ExportKey<'_>>()
            }
            SearchState::Found(_) => 0,
        };
        size_of::<Search<'_>>() + self.requirement.capacity() + state
    }
}

impl Watch<'_> {
    pub(crate) const fn new(protocol: String) -> Self {
        Self {
            protocol,
            delivered: Vec::new(),
            waiting: None,
        }
    }

    fn waits(&self, key: &Arc<()>) -> bool {
        self.waiting
            .as_ref()
            .is_some_and(|waiting| Arc::ptr_eq(&waiting.key, key))
    }
}

impl<'a> Searches<'a> {
    pub(crate) fn reserve(&mut self) -> Result<u64, SessionError> {
        let id = self.next;
        self.next = id.checked_add(1).ok_or(SessionError::NoSpace)?;
        self.searches
            .try_reserve(1)
            .map_err(|_| SessionError::NoSpace)?;
        Ok(id)
    }

    pub(crate) fn push(&mut self, id: u64, mut search: Search<'a>) {
        search.id = id;
        self.searches.push(search);
    }

    pub(crate) fn get(&self, id: u64) -> Option<&Search<'a>> {
        self.searches.get(self.position(id)?)
    }

    pub(crate) fn found(&self, id: u64) -> Option<(&Search<'a>, Export<'a>)> {
        let search = self.get(id)?;
        match search.state {
            SearchState::Found(export) => Some((search, export)),
            _ => None,
        }
    }

    pub(crate) fn watching(&self, id: u64) -> bool {
        self.get(id)
            .is_some_and(|search| matches!(search.state, SearchState::Watch(_)))
    }

    pub(crate) fn forget(&mut self, badge: u64, search: Option<u64>) {
        if let Some(position) = search.and_then(|id| self.position(id)) {
            self.searches.remove(position);
        } else {
            self.searches.retain(|search| search.owner != badge);
        }
    }

    pub(crate) fn held(&self, mut held: Held, owner: Option<u64>) -> Held {
        for search in &self.searches {
            if owner.is_none_or(|owner| search.owner == owner) {
                held.bytes += search.bytes();
            }
        }
        held
    }

    pub(crate) fn begin_next(&mut self, id: u64, key: Arc<()>) -> Result<(), SessionError> {
        match &mut self.get_mut(id).ok_or(SessionError::Refused)?.state {
            SearchState::Watch(watch) => {
                let replaced = watch.waiting.replace(NextWaiter { key, waker: None });
                if let Some(waker) = replaced.and_then(|waiting| waiting.waker) {
                    waker.wake();
                }
                Ok(())
            }
            SearchState::Enumeration(_) => Ok(()),
            SearchState::Found(_) => Err(SessionError::Refused),
        }
    }

    pub(crate) fn cancel_next(&mut self, id: u64, key: &Arc<()>) {
        if let Some(watch) = self.watch_mut(id)
            && watch.waits(key)
        {
            watch.waiting = None;
        }
    }

    pub(crate) fn watched(
        &self,
        id: u64,
        key: &Arc<()>,
    ) -> Result<(&Search<'a>, &str, &[ExportKey<'a>]), SessionError> {
        let search = self.get(id).ok_or(SessionError::Refused)?;
        match &search.state {
            SearchState::Watch(watch) if watch.waits(key) => {
                Ok((search, watch.protocol.as_str(), watch.delivered.as_slice()))
            }
            _ => Err(SessionError::Refused),
        }
    }

    pub(crate) fn park(&mut self, id: u64, waker: &Waker) {
        if let Some(waiting) = self.watch_mut(id).and_then(|watch| watch.waiting.as_mut()) {
            waiting.waker = Some(waker.clone());
        }
    }

    pub(crate) fn claim(
        &mut self,
        id: u64,
        admitted: Result<(), SessionError>,
    ) -> Result<(), SessionError> {
        let watch = self.watch_mut(id).ok_or(SessionError::Refused)?;
        watch.waiting = None;
        admitted?;
        watch
            .delivered
            .try_reserve_exact(1)
            .map_err(|_| SessionError::NoSpace)
    }

    pub(crate) fn wake_watches(&mut self) {
        let wakers: Vec<_> = self
            .searches
            .iter_mut()
            .filter_map(|search| match &mut search.state {
                SearchState::Watch(watch) => watch.waiting.as_mut()?.waker.take(),
                _ => None,
            })
            .collect();
        for waker in wakers {
            waker.wake();
        }
    }

    pub(crate) fn pop_enumerated(&mut self, id: u64) -> Result<Option<Export<'a>>, SessionError> {
        let Some(Search {
            state: SearchState::Enumeration(snapshot),
            ..
        }) = self.get_mut(id)
        else {
            return Err(SessionError::Refused);
        };

        let export = snapshot.pop_front();
        if export.is_none() {
            *snapshot = VecDeque::new();
        }
        Ok(export)
    }

    pub(crate) fn finish_next(&mut self, receipt: &NextReceipt<'a>, delivered: bool) {
        match *receipt {
            NextReceipt::Enumeration { search, export } if !delivered => {
                if let Some(Search {
                    state: SearchState::Enumeration(snapshot),
                    ..
                }) = self.get_mut(search)
                {
                    snapshot.push_front(export);
                }
            }
            NextReceipt::Watch { search, key } if delivered => {
                if let Some(watch) = self.watch_mut(search) {
                    watch.delivered.push(key);
                }
            }
            _ => {}
        }
    }

    fn get_mut(&mut self, id: u64) -> Option<&mut Search<'a>> {
        let position = self.position(id)?;
        self.searches.get_mut(position)
    }

    fn watch_mut(&mut self, id: u64) -> Option<&mut Watch<'a>> {
        match &mut self.get_mut(id)?.state {
            SearchState::Watch(watch) => Some(watch),
            _ => None,
        }
    }

    fn position(&self, id: u64) -> Option<usize> {
        // Идентификаторы поисков строго возрастают, в том числе после удаления прежних поисков.
        self.searches
            .binary_search_by_key(&id, |search| search.id)
            .ok()
    }
}

pub(crate) const fn enumeration_bytes(requirement: &str, matches: usize) -> usize {
    (size_of::<Search<'_>>() + requirement.len() + Records::ISSUE_BYTES)
        .saturating_add(matches.saturating_mul(size_of::<Export<'_>>()))
}

pub(crate) const fn watch_bytes(requirement: &str, protocol: &str) -> usize {
    enumeration_bytes(requirement, 0) + protocol.len()
}

pub(crate) const fn watch_found_bytes(requirement: &str) -> usize {
    enumeration_bytes(requirement, 0) + size_of::<ExportKey<'_>>()
}

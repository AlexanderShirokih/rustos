//! Тома процесса: у каждого набора атрибутов заявки своё состояние файловой системы.

use alloc::vec::Vec;

use component_abi::{AttributeSet, Attributes};
use filesystem_abi::FileSystemError;

use crate::service::{Departed, FileSystemState};

pub(crate) struct Volume<B> {
    attributes: AttributeSet,
    state: FileSystemState<B>,
}

pub(crate) struct Volumes<B> {
    volumes: Vec<Volume<B>>,
}

impl<B> Volume<B> {
    pub(crate) fn new(attributes: Attributes<'_>, state: FileSystemState<B>) -> Self {
        Self {
            attributes: AttributeSet::new(attributes),
            state,
        }
    }
}

impl<B> Default for Volumes<B> {
    fn default() -> Self {
        Self {
            volumes: Vec::new(),
        }
    }
}

impl<B> Volumes<B> {
    pub(crate) fn find(&self, attributes: Attributes<'_>) -> Option<usize> {
        self.volumes
            .iter()
            .position(|volume| volume.attributes.as_attributes().same_set(attributes))
    }

    pub(crate) fn insert(&mut self, volume: Volume<B>) -> Result<usize, FileSystemError> {
        // Том того же набора, добавленный между поиском и вставкой, остаётся, а новый
        // отбрасывается.
        if let Some(index) = self.find(volume.attributes.as_attributes()) {
            return Ok(index);
        }

        self.volumes
            .try_reserve(1)
            .map_err(|_| FileSystemError::NoSpace)?;
        self.volumes.push(volume);
        Ok(self.volumes.len().saturating_sub(1))
    }

    pub(crate) fn of(&self, badge: u64) -> usize {
        self.volumes
            .iter()
            .position(|volume| volume.state.serves(badge))
            .unwrap_or_default()
    }

    pub(crate) fn state(&mut self, volume: usize) -> Option<&mut FileSystemState<B>> {
        self.volumes.get_mut(volume).map(|volume| &mut volume.state)
    }

    pub(crate) fn remove_session(&mut self, badge: u64) -> Option<(usize, Departed)> {
        self.volumes
            .iter_mut()
            .enumerate()
            .find_map(|(index, volume)| Some((index, volume.state.remove_session(badge)?)))
    }
}

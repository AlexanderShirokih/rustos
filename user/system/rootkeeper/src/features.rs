//! Реестр признаков, опубликованных компонентами через протокол `Features`.

use alloc::{string::String, vec::Vec};

use bootstrap_abi::{FEATURE_MAX_BYTES, FeaturesError};
use component_abi::ComponentManifest;

use crate::records::owned;

const FEATURES_MAX: usize = 256;

struct Feature {
    name: String,
    publisher: u64,
}

#[derive(Default)]
pub(crate) struct Features {
    published: Vec<Feature>,
}

impl Features {
    pub(crate) fn publish(&mut self, publisher: u64, feature: &str) -> Result<(), FeaturesError> {
        if feature.is_empty() || feature.len() > FEATURE_MAX_BYTES {
            return Err(FeaturesError::Invalid);
        }

        if self
            .published
            .iter()
            .any(|known| known.publisher == publisher && known.name == feature)
        {
            return Ok(());
        }

        if self.published.len() >= FEATURES_MAX || self.published.try_reserve(1).is_err() {
            return Err(FeaturesError::NoSpace);
        }
        let name = owned(feature).ok_or(FeaturesError::NoSpace)?;
        self.published.push(Feature { name, publisher });
        Ok(())
    }

    pub(crate) fn cover(&self, manifest: &ComponentManifest<'_>) -> bool {
        manifest.features().all(|required| {
            self.published
                .iter()
                .any(|feature| feature.name.as_str() == required)
        })
    }

    pub(crate) fn forget(&mut self, publisher: u64) {
        self.published
            .retain(|feature| feature.publisher != publisher);
    }
}

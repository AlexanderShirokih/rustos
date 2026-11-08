//! Требования runtime-импортёров, которые обслуживает родитель.

use alloc::{string::String, vec::Vec};

use component_abi::{
    LOG_REQUIREMENT, PROTOCOL_ID_MAX, REQUIREMENT_NAME_MAX, RequirementDeclaration, RequirementMode,
};

use crate::ImporterRequirement;

struct Binding {
    name: String,
    protocol: String,
    mode: RequirementMode,
}

#[derive(Default)]
pub(crate) struct Importers {
    bindings: Vec<Vec<Binding>>,
}

pub(crate) struct Bindings(Vec<Binding>);

impl Importers {
    pub(crate) fn next(&self) -> usize {
        self.bindings.len()
    }

    pub(crate) fn push(&mut self, bindings: Bindings) {
        self.bindings.push(bindings.0);
    }

    pub(crate) fn mode(
        &self,
        importer: usize,
        name: &str,
        protocol: &str,
    ) -> Option<RequirementMode> {
        self.bindings
            .get(importer)?
            .iter()
            .find(|binding| binding.name == name && binding.protocol == protocol)
            .map(|binding| binding.mode)
    }
}

impl Bindings {
    pub(crate) fn of(requirements: &[ImporterRequirement]) -> Result<Self, usize> {
        let mut bound: Vec<Binding> = Vec::with_capacity(requirements.len());
        for (index, requirement) in requirements.iter().enumerate() {
            let binding = binding(&requirement.declaration, &bound).ok_or(index)?;
            bound.push(binding);
        }
        Ok(Self(bound))
    }
}

fn binding(requirement: &RequirementDeclaration, bound: &[Binding]) -> Option<Binding> {
    let name = requirement.name();
    let protocol = requirement.protocol();
    let name_valid = !name.is_empty()
        && name != LOG_REQUIREMENT
        && name.len() <= REQUIREMENT_NAME_MAX
        && bound.iter().all(|binding| binding.name != name);
    let protocol_valid = !protocol.is_empty() && protocol.len() <= PROTOCOL_ID_MAX;

    (name_valid && protocol_valid).then(|| Binding {
        name: String::from(name),
        protocol: String::from(protocol),
        mode: requirement.mode(),
    })
}

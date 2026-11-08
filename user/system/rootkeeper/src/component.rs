use component_abi::RequirementDeclaration;
use syscall::ProcessName;
use userland::DecodedProgram;

/// Описание компонента для добавления родителем. Строки и программа доступны до конца записи.
#[derive(Clone, Copy)]
pub struct Component<'a> {
    pub name: ProcessName<'a>,
    /// Каталог программы в образе.
    pub executable: &'a str,
    pub program: DecodedProgram<'a>,
    pub memory_limit: u64,
    pub restarts: u32,
}

/// Требование runtime-импортёра.
pub struct ImporterRequirement {
    pub declaration: RequirementDeclaration,
}

use crate::RUNTIME_DIR;
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    Vm,
    Outside,
}

impl Place {
    pub fn here() -> Self {
        if Path::new(RUNTIME_DIR).is_dir() {
            Self::Vm
        } else {
            Self::Outside
        }
    }
}

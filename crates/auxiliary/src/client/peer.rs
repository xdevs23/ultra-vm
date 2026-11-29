use crate::name::Name;
use crate::remote;
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::fmt;

#[derive(Debug)]
pub enum Fault {
    Unreachable(String),
    Refused(String),
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreachable(reason) | Self::Refused(reason) => f.write_str(reason),
        }
    }
}

pub struct Peer<'a> {
    pub name: &'a Name,
    unreachable: Option<String>,
}

impl<'a> Peer<'a> {
    pub fn new(name: &'a Name) -> Self {
        Self {
            name,
            unreachable: None,
        }
    }

    pub fn call<Q: Serialize, T: DeserializeOwned>(
        &mut self,
        command: &str,
        request: &Q,
    ) -> Result<T, Fault> {
        if let Some(reason) = &self.unreachable {
            return Err(Fault::Unreachable(reason.clone()));
        }
        match remote::call::<Q, Result<T, String>>(self.name, command, request) {
            Ok(answer) => answer.map_err(Fault::Refused),
            Err(reason) => {
                self.unreachable = Some(reason.clone());
                Err(Fault::Unreachable(reason))
            }
        }
    }

    pub fn unreachable(&self) -> Option<&str> {
        self.unreachable.as_deref()
    }
}

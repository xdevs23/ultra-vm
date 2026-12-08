use super::carry::Carrier;
use super::rules;
use super::voidport::Rule;
use crate::name::Name;
use crate::proto::{Mode, Served};
use std::collections::{BTreeMap, HashMap};

pub struct Shared {
    pub guest_path: String,
    pub mode: Mode,
    pub rules: Vec<Rule>,
    pub carrier: Option<Carrier>,
}

#[derive(Default)]
pub struct Shares {
    by_name: HashMap<Name, BTreeMap<String, Shared>>,
}

impl Shares {
    pub fn insert(&mut self, name: &Name, host_path: &str, shared: Shared) -> Option<Shared> {
        self.by_name
            .entry(name.clone())
            .or_default()
            .insert(host_path.to_owned(), shared)
    }

    pub fn remove(&mut self, name: &Name, host_path: &str) -> Option<Shared> {
        self.by_name.get_mut(name)?.remove(host_path)
    }

    pub fn restore(&mut self, name: &Name, host_path: &str, earlier: Option<Shared>) {
        match earlier {
            Some(shared) => {
                self.insert(name, host_path, shared);
            }
            None => {
                self.remove(name, host_path);
            }
        }
    }

    pub fn host_path(&self, name: &Name, guest_path: &str) -> Option<String> {
        self.by_name
            .get(name)?
            .iter()
            .find(|(_, shared)| shared.guest_path == guest_path)
            .map(|(host_path, _)| host_path.clone())
    }

    pub fn served(&self, name: &Name) -> Vec<Served> {
        self.by_name
            .get(name)
            .into_iter()
            .flat_map(BTreeMap::values)
            .map(|shared| Served {
                path: shared.guest_path.clone(),
                mode: shared.mode,
            })
            .collect()
    }

    pub fn rules(&self, name: &Name) -> Vec<Rule> {
        rules::combined(
            self.by_name
                .get(name)
                .into_iter()
                .flatten()
                .map(|(host_path, shared)| (host_path.as_str(), shared.rules.as_slice())),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::broker::voidport::ShareMode;

    fn shared(guest_path: &str, host_path: &str) -> Shared {
        Shared {
            guest_path: guest_path.into(),
            mode: Mode::Ro,
            rules: vec![Rule {
                path: host_path.into(),
                mode: ShareMode::Ro,
                pattern: None,
                target: Some(host_path.into()),
                names_file: None,
            }],
            carrier: None,
        }
    }

    #[test]
    fn a_share_is_found_by_its_guest_path_and_withdrawn_whole() {
        let builder: Name = "builder".parse().unwrap();
        let other: Name = "other".parse().unwrap();
        let mut shares = Shares::default();
        shares.insert(
            &builder,
            "/home/u/.state",
            shared("/root/.state", "/home/u/.state"),
        );
        shares.insert(&builder, "/srv/p", shared("/srv/p", "/srv/p"));
        shares.insert(&other, "/srv/q", shared("/srv/q", "/srv/q"));

        assert_eq!(
            shares.host_path(&builder, "/root/.state").as_deref(),
            Some("/home/u/.state")
        );
        assert_eq!(shares.host_path(&other, "/srv/p"), None);

        let earlier = shares.remove(&builder, "/srv/p");
        assert_eq!(
            shares.served(&builder),
            vec![Served {
                path: "/root/.state".into(),
                mode: Mode::Ro
            }]
        );
        assert_eq!(shares.rules(&builder).len(), 1);
        shares.restore(&builder, "/srv/p", earlier);
        assert_eq!(shares.rules(&builder).len(), 2);
        assert_eq!(shares.rules(&other).len(), 1);
    }
}

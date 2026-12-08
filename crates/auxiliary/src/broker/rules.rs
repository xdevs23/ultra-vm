use super::voidport::{Rule, ShareMode};
use crate::proto::Mode;

pub fn within(path: &str, root: &str) -> bool {
    root == "/"
        || path == root
        || path
            .strip_prefix(root)
            .is_some_and(|rest| rest.starts_with('/'))
}

pub fn for_share(
    vm_rules: &[Rule],
    namespace_path: &str,
    host_path: &str,
    mode: Mode,
    allowed: ShareMode,
) -> Vec<Rule> {
    let share = Rule {
        path: host_path.to_owned(),
        mode: share_mode(mode, allowed),
        pattern: None,
        target: Some(host_path.to_owned()),
        names_file: None,
    };
    let mut beneath: Vec<Rule> = vm_rules
        .iter()
        .filter(|rule| {
            within(&rule.path, namespace_path)
                && (rule.path != namespace_path || narrows_its_path(rule))
        })
        .map(|rule| Rule {
            path: moved(&rule.path, namespace_path, host_path),
            mode: match (rule.mode, mode) {
                (ShareMode::Rw, Mode::Ro) => ShareMode::Ro,
                (kept, _) => kept,
            },
            ..rule.clone()
        })
        .collect();
    beneath.sort_by_key(|rule| (rule.path.len(), narrows_its_path(rule)));
    std::iter::once(share).chain(beneath).collect()
}

pub fn combined<'a>(shares: impl IntoIterator<Item = (&'a str, &'a [Rule])>) -> Vec<Rule> {
    let mut shares: Vec<_> = shares.into_iter().collect();
    shares.sort_by_key(|(host_path, _)| host_path.len());
    shares
        .into_iter()
        .fold(Vec::new(), |mut combined, (host_path, rules)| {
            combined.retain(|rule| !within(&rule.path, host_path));
            combined.extend_from_slice(rules);
            combined
        })
}

pub fn changes(present: &[Rule], wanted: &[Rule]) -> (Vec<Rule>, Vec<Rule>) {
    let mut removed: Vec<Rule> = present
        .iter()
        .filter(|rule| !wanted.contains(rule))
        .cloned()
        .collect();
    removed.sort_by_key(|rule| {
        (
            std::cmp::Reverse(rule.path.len()),
            rule.target.is_some() && rule.names_file.is_none(),
        )
    });
    let added = wanted
        .iter()
        .filter(|rule| !present.contains(rule))
        .cloned()
        .collect();
    (removed, added)
}

fn narrows_its_path(rule: &Rule) -> bool {
    rule.pattern.is_some() || rule.names_file.is_some()
}

fn moved(path: &str, from: &str, to: &str) -> String {
    let rest = if from == "/" {
        path
    } else {
        &path[from.len()..]
    };
    if to == "/" {
        if rest.is_empty() {
            "/".to_owned()
        } else {
            rest.to_owned()
        }
    } else {
        format!("{to}{rest}")
    }
}

fn share_mode(mode: Mode, allowed: ShareMode) -> ShareMode {
    match (mode, allowed) {
        (_, ShareMode::Immutable) => ShareMode::Immutable,
        (Mode::Ro, _) => ShareMode::Ro,
        (Mode::Rw, _) => ShareMode::Rw,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(path: &str, mode: ShareMode, pattern: Option<&str>, target: Option<&str>) -> Rule {
        Rule {
            path: path.into(),
            mode,
            pattern: pattern.map(Into::into),
            target: target.map(Into::into),
            names_file: None,
        }
    }

    fn allowlist_over_base() -> [Rule; 2] {
        [
            rule("/srv/cache", ShareMode::Rw, None, Some("/vms/a/cache")),
            Rule {
                names_file: Some("/closure/names".into()),
                ..rule("/srv/cache", ShareMode::Immutable, None, Some("/srv/cache"))
            },
        ]
    }

    fn host_store_allowlist() -> Rule {
        Rule {
            names_file: Some("/closure/store-paths".into()),
            ..rule("/nix/.ro-store", ShareMode::Immutable, None, Some("/nix/store"))
        }
    }

    fn vm_namespace() -> Vec<Rule> {
        vec![
            rule("/home/u/p", ShareMode::Rw, None, Some("/home/u/p")),
            rule(
                "/home/u/p/.isolated-vm-config",
                ShareMode::Hidden,
                None,
                None,
            ),
            rule("/home/u/p/vendor", ShareMode::Ro, None, None),
            rule("/home/u/p", ShareMode::Hidden, Some(".env*"), None),
            rule(
                "/home/u/.state",
                ShareMode::Rw,
                None,
                Some("/home/u/.state"),
            ),
            rule("/home/u/.state/sessions/*", ShareMode::Hidden, None, None),
            rule(
                "/home/u/project-two",
                ShareMode::Rw,
                None,
                Some("/home/u/project-two"),
            ),
        ]
    }

    #[test]
    fn a_share_carries_the_rules_beneath_it_and_nothing_beside_it() {
        let rules = for_share(
            &vm_namespace(),
            "/home/u/p",
            "/home/u/p",
            Mode::Rw,
            ShareMode::Rw,
        );
        let paths: Vec<(&str, ShareMode)> = rules
            .iter()
            .map(|rule| (rule.path.as_str(), rule.mode))
            .collect();
        assert_eq!(
            paths,
            vec![
                ("/home/u/p", ShareMode::Rw),
                ("/home/u/p", ShareMode::Hidden),
                ("/home/u/p/vendor", ShareMode::Ro),
                ("/home/u/p/.isolated-vm-config", ShareMode::Hidden),
            ]
        );
        assert_eq!(rules[0].target.as_deref(), Some("/home/u/p"));
        assert_eq!(rules[1].pattern.as_deref(), Some(".env*"));
    }

    #[test]
    fn a_read_only_share_makes_everything_beneath_it_read_only() {
        let rules = for_share(
            &vm_namespace(),
            "/home/u",
            "/home/u",
            Mode::Ro,
            ShareMode::Rw,
        );
        assert!(rules.iter().all(|rule| rule.mode != ShareMode::Rw));
        assert!(
            rules
                .iter()
                .any(|rule| rule.path == "/home/u/.state/sessions/*"
                    && rule.mode == ShareMode::Hidden)
        );
    }

    #[test]
    fn rules_move_with_a_path_grafted_from_elsewhere() {
        let vm = vec![
            rule("/data", ShareMode::Rw, None, Some("/srv/data")),
            rule("/data/private", ShareMode::Hidden, None, None),
        ];
        let rules = for_share(&vm, "/data", "/srv/data", Mode::Rw, ShareMode::Rw);
        assert_eq!(rules[0].path, "/srv/data");
        assert_eq!(rules[1].path, "/srv/data/private");
    }

    #[test]
    fn withdrawing_a_nested_share_keeps_what_its_parent_hides_beneath_it() {
        let vm = vm_namespace();
        let parent = for_share(&vm, "/home/u/p", "/home/u/p", Mode::Ro, ShareMode::Rw);
        let nested = for_share(
            &vm,
            "/home/u/p/vendor",
            "/home/u/p/vendor",
            Mode::Rw,
            ShareMode::Rw,
        );
        let both = combined([
            ("/home/u/p/vendor", nested.as_slice()),
            ("/home/u/p", parent.as_slice()),
        ]);
        assert_eq!(both[0], parent[0]);
        assert!(both.contains(&nested[0]));

        let (removed, added) = changes(&both, &combined([("/home/u/p", parent.as_slice())]));
        assert_eq!(removed, vec![nested[0].clone()]);
        assert_eq!(
            added,
            vec![rule("/home/u/p/vendor", ShareMode::Ro, None, None)]
        );
    }

    #[test]
    fn rules_go_children_first_and_come_back_parents_first() {
        let graft = rule("/a", ShareMode::Rw, None, Some("/a"));
        let pattern = rule("/a", ShareMode::Hidden, Some(".env*"), None);
        let child = rule("/a/b", ShareMode::Ro, None, None);
        let present = [graft.clone(), pattern.clone(), child.clone()];
        let (removed, added) = changes(&present, &[]);
        assert_eq!(removed, vec![child.clone(), pattern.clone(), graft.clone()]);
        assert!(added.is_empty());
        let (removed, added) = changes(&[], &present);
        assert!(removed.is_empty());
        assert_eq!(added, present);
    }

    #[test]
    fn a_share_above_an_allowlist_keeps_it_after_its_base_graft() {
        let [base, allowlist] = allowlist_over_base();
        for shared in ["/srv", "/"] {
            let rules = for_share(&allowlist_over_base(), shared, shared, Mode::Ro, ShareMode::Rw);
            assert_eq!(
                rules[1..],
                [
                    Rule {
                        mode: ShareMode::Ro,
                        ..base.clone()
                    },
                    allowlist.clone(),
                ],
                "sharing {shared}"
            );
        }
    }

    #[test]
    fn sharing_the_allowlisted_directory_itself_keeps_its_allowlist() {
        let [_, allowlist] = allowlist_over_base();
        let rules = for_share(
            &allowlist_over_base(),
            "/srv/cache",
            "/srv/cache",
            Mode::Ro,
            ShareMode::Rw,
        );
        assert_eq!(
            rules,
            [
                rule("/srv/cache", ShareMode::Ro, None, Some("/srv/cache")),
                allowlist,
            ]
        );
    }

    #[test]
    fn sharing_a_path_the_host_store_allowlist_admits_keeps_it_immutable() {
        let host_path = "/nix/store/abc-listed";
        let rules = for_share(
            &[host_store_allowlist()],
            "/nix/.ro-store/abc-listed",
            host_path,
            Mode::Ro,
            ShareMode::Immutable,
        );
        assert_eq!(
            rules,
            [rule(host_path, ShareMode::Immutable, None, Some(host_path))]
        );
    }

    #[test]
    fn an_allowlist_is_added_after_its_base_graft_and_removed_before_it() {
        let [base, allowlist] = allowlist_over_base();
        let wanted = for_share(
            &[allowlist.clone(), base.clone()],
            "/srv",
            "/srv",
            Mode::Rw,
            ShareMode::Rw,
        );
        let (removed, added) = changes(&[], &wanted);
        assert!(removed.is_empty());
        assert_eq!(added[1..], [base.clone(), allowlist.clone()]);

        let (removed, added) = changes(&[base.clone(), allowlist.clone()], &[]);
        assert_eq!(removed, [allowlist, base]);
        assert!(added.is_empty());
    }

    #[test]
    fn within_compares_whole_components() {
        assert!(within("/a/b", "/a"));
        assert!(within("/a", "/a"));
        assert!(!within("/ab", "/a"));
        assert!(within("/anything", "/"));
    }
}

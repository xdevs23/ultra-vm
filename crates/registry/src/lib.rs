#![forbid(unsafe_code)]

pub mod retention;

use std::path::PathBuf;

#[must_use]
pub fn directory() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".local/share"))
        })
        .unwrap_or_else(|| PathBuf::from(".local/share"))
        .join("isolated-vm/vms")
}

pub struct Identity<'a> {
    pub id: &'a str,
    pub project: &'a str,
    pub name: &'a str,
}

impl Identity<'_> {
    fn is_exact_match(&self, spec: &str) -> bool {
        self.id == spec
            || (!self.project.is_empty() && self.project == spec)
            || (!self.name.is_empty() && self.name == spec)
    }

    fn is_id_prefix_match(&self, spec: &str) -> bool {
        self.id.starts_with(spec)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MatchError {
    NotFound,
    Ambiguous(Vec<String>),
}

/// Select a single VM matching `spec` by exact identity or unique ID prefix.
///
/// # Errors
///
/// Returns [`MatchError::NotFound`] when no VM matches `spec`, or
/// [`MatchError::Ambiguous`] with sorted matching IDs when more than one matches.
pub fn select<T>(
    entries: impl IntoIterator<Item = T>,
    spec: &str,
    identity: impl Fn(&T) -> Identity<'_>,
) -> Result<T, MatchError> {
    if spec.is_empty() {
        return Err(MatchError::NotFound);
    }
    let mut exact: Vec<(String, T)> = Vec::new();
    let mut prefix: Vec<(String, T)> = Vec::new();
    for entry in entries {
        let ident = identity(&entry);
        if ident.is_exact_match(spec) {
            exact.push((ident.id.to_owned(), entry));
        } else if ident.is_id_prefix_match(spec) {
            prefix.push((ident.id.to_owned(), entry));
        }
    }
    let mut matches = if exact.is_empty() { prefix } else { exact };
    match matches.len() {
        0 => Err(MatchError::NotFound),
        1 => Ok(matches.remove(0).1),
        _ => {
            let mut ids: Vec<String> = matches.into_iter().map(|(id, _)| id).collect();
            ids.sort();
            Err(MatchError::Ambiguous(ids))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct Entry {
        id: &'static str,
        project: &'static str,
        name: &'static str,
    }

    fn entry(id: &'static str, project: &'static str, name: &'static str) -> Entry {
        Entry { id, project, name }
    }

    fn pick(entries: &[Entry], spec: &str) -> Result<Entry, MatchError> {
        select(entries.iter().cloned(), spec, |item| Identity {
            id: item.id,
            project: item.project,
            name: item.name,
        })
    }

    #[test]
    fn empty_spec_never_matches_even_with_empty_project_and_name() {
        let entries = [entry("abcd1234", "", "")];
        assert_eq!(pick(&entries, ""), Err(MatchError::NotFound));
    }

    #[test]
    fn exact_match_by_id_project_or_auxiliary_name() {
        let entries = [
            entry("abcd1234", "/srv/app", ""),
            entry("ef567890", "", "builder"),
            entry("11223344", "", ""),
        ];
        assert_eq!(pick(&entries, "abcd1234"), Ok(entries[0].clone()));
        assert_eq!(pick(&entries, "/srv/app"), Ok(entries[0].clone()));
        assert_eq!(pick(&entries, "builder"), Ok(entries[1].clone()));
        assert_eq!(pick(&entries, "/srv/other"), Err(MatchError::NotFound));
    }

    #[test]
    fn exact_match_is_preferred_over_id_prefix_match() {
        let entries = [
            entry("abcd1234", "", ""),
            entry("abcd", "", ""),
            entry("abcd9999", "", ""),
        ];
        assert_eq!(pick(&entries, "abcd"), Ok(entries[1].clone()));
    }

    #[test]
    fn unique_id_prefix_matches_single_vm() {
        let entries = [entry("abcd1234", "", ""), entry("abef5678", "", "")];
        assert_eq!(pick(&entries, "abcd"), Ok(entries[0].clone()));
        assert_eq!(pick(&entries, "abef"), Ok(entries[1].clone()));
    }

    #[test]
    fn ambiguous_id_prefix_fails_deterministically_with_sorted_ids() {
        let entries = [entry("abcd9999", "", ""), entry("abcd1234", "", "")];
        assert_eq!(
            pick(&entries, "abcd"),
            Err(MatchError::Ambiguous(vec![
                "abcd1234".into(),
                "abcd9999".into(),
            ]))
        );
    }

    #[test]
    fn ambiguous_project_fails_with_sorted_ids() {
        let entries = [
            entry("22222222", "/srv/app", ""),
            entry("11111111", "/srv/app", ""),
        ];
        assert_eq!(
            pick(&entries, "/srv/app"),
            Err(MatchError::Ambiguous(vec![
                "11111111".into(),
                "22222222".into(),
            ]))
        );
    }
}

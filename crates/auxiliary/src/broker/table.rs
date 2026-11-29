use super::rules::within;

pub fn namespace_path(table: &str, guest_path: &str) -> String {
    table
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            Some((fields.next()?, fields.next()?))
        })
        .filter(|(_, mountpoint)| within(guest_path, mountpoint))
        .max_by_key(|(_, mountpoint)| mountpoint.len())
        .map_or_else(
            || guest_path.to_owned(),
            |(source, mountpoint)| {
                let rest = if mountpoint == "/" {
                    guest_path
                } else {
                    &guest_path[mountpoint.len()..]
                };
                format!("{}{rest}", source.trim_end_matches('/'))
            },
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    const TABLE: &str = "\
/home/u/p /home/u/p direct directory rw
/home/u/.state /root/.state direct directory rw
/home/u/.state /home/u/.state direct directory rw
/nix/store/abc-terminfo/share/terminfo /run/host-terminfo direct directory ro
";

    #[test]
    fn a_guest_path_is_found_under_its_mount() {
        assert_eq!(namespace_path(TABLE, "/home/u/p/src"), "/home/u/p/src");
        assert_eq!(
            namespace_path(TABLE, "/root/.state/cache"),
            "/home/u/.state/cache"
        );
        assert_eq!(namespace_path(TABLE, "/root/.state"), "/home/u/.state");
    }

    #[test]
    fn a_path_under_no_mount_is_its_own_namespace_path() {
        assert_eq!(namespace_path(TABLE, "/srv/granted"), "/srv/granted");
        assert_eq!(namespace_path(TABLE, "/home/u/project"), "/home/u/project");
    }
}

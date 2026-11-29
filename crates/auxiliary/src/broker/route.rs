use serde::Deserialize;
use std::net::IpAddr;
use std::process::Command;

#[derive(Deserialize)]
struct Route {
    prefsrc: Option<IpAddr>,
}

pub fn source_address(towards: IpAddr) -> Result<IpAddr, String> {
    let output = Command::new("ip")
        .args(["-j", "route", "get"])
        .arg(towards.to_string())
        .output()
        .map_err(|error| format!("ip: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "this host has no route to {towards}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    first_source(&output.stdout)
        .ok_or_else(|| format!("the route to {towards} names no source address"))
}

fn first_source(json: &[u8]) -> Option<IpAddr> {
    serde_json::from_slice::<Vec<Route>>(json)
        .ok()?
        .into_iter()
        .find_map(|route| route.prefsrc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_source_address_is_read_from_the_route() {
        let json = br#"[{"dst":"192.0.2.40","dev":"enp3s0","prefsrc":"192.0.2.23","flags":[],"uid":1000,"cache":[]}]"#;
        assert_eq!(first_source(json), Some("192.0.2.23".parse().unwrap()));
        assert_eq!(first_source(b"[]"), None);
    }
}

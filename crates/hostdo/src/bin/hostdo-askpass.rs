// SPDX-License-Identifier: MIT
fn main() {
    std::process::exit(match hostdo::askpass::run() {
        Ok(true) => 0,
        _ => 1,
    });
}

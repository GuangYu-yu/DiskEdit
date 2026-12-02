use std::env;

fn main() {
    println!("cargo:rerun-if-env-changed=DISKEDIT_VERSION");
    let version = env::var("DISKEDIT_VERSION")
        .ok()
        .map(|value| value.trim_start_matches('v').to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| env::var("CARGO_PKG_VERSION").expect("cargo sets CARGO_PKG_VERSION"));
    println!("cargo:rustc-env=DISKEDIT_VERSION={version}");
}

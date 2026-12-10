//! Stamps the compile instant — or `SOURCE_DATE_EPOCH` when set — so the running
//! binary can report when it was built. `cargo:rerun-if-changed` is scoped to the
//! crate's own inputs, so editing `README.md` no longer forces a rebuild.

/// `1980-01-01T00:00:00Z`: the value nix-shell pins in its environment to mean
/// "reproducible, no date", not an actual build time.
const NIX_PLACEHOLDER_EPOCH: u64 = 315_532_800;

fn main() {
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed=src");
    let secs = std::env::var("SOURCE_DATE_EPOCH")
        .ok()
        .and_then(|stamp| stamp.parse::<u64>().ok())
        .filter(|secs| *secs != NIX_PLACEHOLDER_EPOCH)
        .unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0)
        });
    println!("cargo:rustc-env=GHOSTWAVE_BUILD_EPOCH={secs}");
}

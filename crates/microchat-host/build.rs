use std::path::Path;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=MICROCHAT_BUILD_HASH");

    for hint in ["../../.git/HEAD", "../../.git/index"] {
        if Path::new(hint).exists() {
            println!("cargo:rerun-if-changed={hint}");
        }
    }

    let hash = match std::env::var("MICROCHAT_BUILD_HASH") {
        Ok(value) if !value.trim().is_empty() => {
            value.trim().chars().take(7).collect::<String>()
        }
        _ => git_hash().unwrap_or_else(|| "unknown".to_string()),
    };

    println!("cargo:rustc-env=MICROCHAT_BUILD_HASH={hash}");
}

fn git_hash() -> Option<String> {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").ok()?;
    let output = Command::new("git")
        .args(["rev-parse", "--short=7", "HEAD"])
        .current_dir(manifest_dir)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let hash = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if hash.is_empty() {
        None
    } else {
        Some(hash)
    }
}

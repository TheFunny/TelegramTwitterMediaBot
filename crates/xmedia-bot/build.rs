use std::env;
use std::path::Path;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=locales");
    println!("cargo:rerun-if-env-changed=GIT_SHA");

    // Watch git HEAD when building from a checkout so switching commits refreshes the hash.
    let git_head = Path::new("../../.git/HEAD");
    if git_head.exists() {
        println!("cargo:rerun-if-changed=../../.git/HEAD");
        if let Ok(head) = std::fs::read_to_string(git_head)
            && let Some(ref_path) = head.trim().strip_prefix("ref: ")
        {
            let full_ref = Path::new("../../.git").join(ref_path);
            if full_ref.exists() {
                println!("cargo:rerun-if-changed={}", full_ref.display());
            }
        }
    }

    let target = env::var("TARGET").unwrap_or_else(|_| "unknown".to_string());
    let profile = env::var("PROFILE").unwrap_or_else(|_| "unknown".to_string());
    let rustc = rustc_short_version().unwrap_or_else(|| "unknown".to_string());
    let git_sha = env::var("GIT_SHA")
        .ok()
        .and_then(|s| normalize_git_sha(&s))
        .or_else(git_short_sha)
        .unwrap_or_default();

    println!("cargo:rustc-env=BUILD_TARGET={target}");
    println!("cargo:rustc-env=BUILD_PROFILE={profile}");
    println!("cargo:rustc-env=BUILD_RUSTC={rustc}");
    println!("cargo:rustc-env=BUILD_GIT_SHA={git_sha}");
}

fn normalize_git_sha(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Match `git rev-parse --short HEAD` (7 hex chars) when CI passes a full 40-char SHA.
    let short = if trimmed.len() > 7 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        &trimmed[..7]
    } else {
        trimmed
    };
    Some(short.to_string())
}

fn rustc_short_version() -> Option<String> {
    let rustc = env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string());
    let output = Command::new(rustc).arg("--version").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    // `rustc 1.95.0 (hash date)` -> `1.95.0`
    text.split_whitespace().nth(1).map(str::to_string)
}

fn git_short_sha() -> Option<String> {
    let output = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let sha = String::from_utf8(output.stdout).ok()?;
    let sha = sha.trim();
    (!sha.is_empty()).then(|| sha.to_string())
}

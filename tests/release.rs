//! scripts/package.sh, run on the binary under test.

use std::path::Path;
use std::process::{Command, Output};

fn package(tag: &str, target: &str, outdir: &Path) -> Output {
    Command::new(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/package.sh"))
        .args([tag, env!("CARGO_BIN_EXE_offload"), target])
        .arg(outdir)
        .output()
        .unwrap()
}

fn outdir() -> std::path::PathBuf {
    std::env::temp_dir().join(format!("offload-release-{}", uuid::Uuid::new_v4().simple()))
}

#[test]
fn packages_the_binary_and_license() {
    let out = outdir();
    let tag = concat!("v", env!("CARGO_PKG_VERSION"));
    let result = package(tag, "test-target", &out);
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));

    let archives: Vec<_> = std::fs::read_dir(&out).unwrap().map(|e| e.unwrap().path()).collect();
    assert_eq!(archives.len(), 1, "{archives:?}");
    let name = format!("offload-{tag}-test-target");
    assert_eq!(archives[0], out.join(format!("{name}.tar.gz")));

    let listing = Command::new("tar").arg("-tzf").arg(&archives[0]).output().unwrap();
    let mut entries: Vec<_> = std::str::from_utf8(&listing.stdout).unwrap().lines().collect();
    entries.sort();
    assert_eq!(entries, [format!("{name}/"), format!("{name}/LICENSE"), format!("{name}/offload")]);
    std::fs::remove_dir_all(out).unwrap();
}

#[test]
fn refuses_a_tag_that_differs_from_the_version() {
    let out = outdir();
    let result = package("v0.0.0", "test-target", &out);
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("does not match"));
    assert!(!out.exists());
}

// The test binary is linked against the host's libc.
#[cfg(all(target_os = "linux", not(target_env = "musl")))]
#[test]
fn refuses_a_dynamic_binary_as_musl() {
    let out = outdir();
    let target = format!("{}-unknown-linux-musl", std::env::consts::ARCH);
    let result = package(concat!("v", env!("CARGO_PKG_VERSION")), &target, &out);
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("not statically linked"));
    assert!(!out.exists());
}

//! Compiles the C example against the static library and runs it, needs a C compiler: `CC`, else `cc`.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The static library cargo built with this test: the newest in `deps`, next to the test binary.
/// - `cargo test` copies it to target/<profile> only when it rebuilds it
fn static_lib() -> PathBuf {
    let deps = std::env::current_exe().unwrap().parent().unwrap().to_owned();
    let is_lib = |path: &Path| path.file_name().unwrap().to_string_lossy().starts_with("libmoq_ffi-") && path.extension().is_some_and(|ext| ext == "a");
    std::fs::read_dir(deps)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| is_lib(path))
        .max_by_key(|path| path.metadata().unwrap().modified().unwrap())
        .expect("libmoq_ffi-*.a")
}

#[test]
fn clock_example() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let exe = Path::new(env!("CARGO_TARGET_TMPDIR")).join("clock");

    let compiled = Command::new(std::env::var("CC").unwrap_or("cc".into()))
        .args(["-Wall", "-Wextra", "-Werror", "-I"])
        .arg(manifest_dir.join("include"))
        .arg(manifest_dir.join("examples/clock.c"))
        .arg(static_lib())
        .args(["-lm", "-o"])
        .arg(&exe)
        .status()
        .expect("C compiler");
    assert!(compiled.success(), "compiling the C example failed");

    let run = Command::new(&exe).output().unwrap();
    let stdout = String::from_utf8_lossy(&run.stdout);
    assert!(run.status.success(), "{stdout}");
    assert!(stdout.contains("ok: 5 of 5 objects"), "{stdout}");
    // odd groups go in datagrams
    assert!(stdout.contains("group 3: tick 3"), "{stdout}");
}

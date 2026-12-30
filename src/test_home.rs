//! Test builds pin `HOME` to a directory that does not exist, before `main`
//! runs and while the process is still single-threaded. Agent locations are
//! resolved under `HOME`, so no test can read, or depend on, the skill
//! directories of whoever runs the suite.

#[used]
#[cfg_attr(
    any(target_os = "linux", target_os = "android"),
    unsafe(link_section = ".init_array")
)]
#[cfg_attr(
    target_vendor = "apple",
    unsafe(link_section = "__DATA,__mod_init_func")
)]
static PIN_HOME: extern "C" fn() = {
    extern "C" fn pin_home() {
        // SAFETY: static initializers run before `main`; no other thread exists.
        unsafe {
            libc::setenv(c"GIT_CONFIG_NOSYSTEM".as_ptr(), c"1".as_ptr(), 1);
            libc::setenv(c"GIT_CONFIG_GLOBAL".as_ptr(), c"/dev/null".as_ptr(), 1);
            libc::setenv(
                c"HOME".as_ptr(),
                c"/nonexistent/skills-test-home".as_ptr(),
                1,
            );
        }
    }
    pin_home
};

#[test]
fn home_is_pinned() {
    assert_eq!(
        std::env::var_os("HOME").as_deref(),
        Some(std::ffi::OsStr::new("/nonexistent/skills-test-home"))
    );
}

/// A new file under `tests/` is its own crate: without `mod common;` it would run unpinned.
#[test]
fn every_integration_test_crate_pins_home() {
    let tests = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    for entry in std::fs::read_dir(tests).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|extension| extension == "rs") {
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(
                text.lines().any(|line| line == "mod common;"),
                "{} must declare `mod common;`",
                path.display()
            );
        }
    }
}

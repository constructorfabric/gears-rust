//! A provider cannot expose a contract that has no REST server.
#![cfg(not(coverage_nightly))]

#[test]
fn a_missing_registrar_does_not_compile() {
    // Native deps like `ring` may fail to build in trybuild sandboxes there.
    if cfg!(all(target_os = "windows", target_env = "gnu")) {
        eprintln!("skipping trybuild on windows-gnu");
        return;
    }
    trybuild::TestCases::new().compile_fail("tests/ui/expose_without_registrar.rs");
}

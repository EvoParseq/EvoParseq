#[test]
fn portable_client_exports_release_licenses() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_evoparseq-client"))
        .arg("--licenses")
        .output()
        .expect("run the portable client's offline license command");
    assert!(output.status.success());
    let expected = ["LICENSE", "GPU-EXCEPTION.md", "THIRD-PARTY.txt"]
        .map(|name| std::fs::read_to_string(std::path::Path::new("..").join(name)).unwrap())
        .join("\n");
    assert_eq!(output.stdout.len(), expected.len());
    assert!(output.stdout == expected.as_bytes());
}

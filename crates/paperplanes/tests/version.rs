use std::process::Command;

fn version(options: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_paperplanes"))
        .arg("version")
        .args(options)
        .output()
        .unwrap()
}

// A manager refuses to send sandboxes to the storage without exactly this answer.
#[test]
fn the_cleaner_says_what_it_knows_about_the_sleep_storage() {
    let answer = version(&["--sleep-storage"]);
    assert!(answer.status.success());
    assert_eq!(answer.stdout, b"1\n");
    assert!(
        !version(&["--sleep-storage", "--upgrade-compat"])
            .status
            .success()
    );
}

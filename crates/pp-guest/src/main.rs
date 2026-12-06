#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "linux")]
fn main() -> std::io::Result<()> {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--protocol-version")) {
        println!("{}", pp_guest::GUEST_PROTOCOL);
        return Ok(());
    }
    linux::run()
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("pp-guest requires Linux");
    std::process::exit(1);
}

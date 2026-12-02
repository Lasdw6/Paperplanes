use std::{fs, io, path::Path};

fn main() -> io::Result<()> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/profile/v0/profile.schema.json");
    fs::create_dir_all(path.parent().unwrap())?;
    let schema = serde_json::to_string_pretty(&pp_profile::schema())?;
    fs::write(path, format!("{schema}\n"))
}

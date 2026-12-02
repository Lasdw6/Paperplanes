use std::{fs, io, path::Path};

fn main() -> io::Result<()> {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contracts/runtime-api/v0/openapi.yaml");
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(path, pp_api::openapi().to_yaml().unwrap())
}

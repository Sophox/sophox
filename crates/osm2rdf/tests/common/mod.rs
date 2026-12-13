//! What the integration tests of `osm2rdf` share.
#![allow(dead_code, reason = "each test file uses some of it")]

use std::fs;
use std::io::Write as _;
use std::path::Path;

use flate2::Compression;
use flate2::write::GzEncoder;

/// Copies a replication directory, with its `.osc` files gzipped as a server serves them.
pub fn copy_gzipped(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let (from, name) = (entry.as_ref().unwrap().path(), entry.unwrap().file_name());
        if from.is_dir() {
            copy_gzipped(&from, &to.join(&name));
        } else if from.extension().is_some_and(|e| e == "osc") {
            let mut gz = GzEncoder::new(
                fs::File::create(to.join(format!("{}.gz", name.to_string_lossy()))).unwrap(),
                Compression::default(),
            );
            gz.write_all(&fs::read(&from).unwrap()).unwrap();
            gz.finish().unwrap();
        } else {
            fs::copy(&from, to.join(&name)).unwrap();
        }
    }
}

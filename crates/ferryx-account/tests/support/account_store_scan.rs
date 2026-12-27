/// Whether any file of the account store (database, journal or lock) holds `needle`.
pub fn persisted(data_dir: &std::path::Path, needle: &str) -> bool {
    std::fs::read_dir(data_dir)
        .expect("data dir")
        .map(|entry| entry.expect("data dir entry").path())
        .filter(|path| path.is_file())
        .any(|path| {
            std::fs::read(path)
                .expect("store file")
                .windows(needle.len())
                .any(|window| window == needle.as_bytes())
        })
}

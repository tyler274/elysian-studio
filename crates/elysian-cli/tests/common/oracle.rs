use std::path::{Path, PathBuf};

pub fn find_gcode_for_plate(outdir: &Path, plate: u32) -> Option<PathBuf> {
    let path = outdir.join(format!("plate_{plate}.gcode"));
    path.is_file().then_some(path)
}

pub struct OracleRunDir(PathBuf);

impl OracleRunDir {
    pub fn new(name: &str) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT_RUN: AtomicU64 = AtomicU64::new(0);
        loop {
            let id = NEXT_RUN.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "elysian-studio-oracle-{name}-{}-{id}",
                std::process::id()
            ));
            match std::fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => panic!("create oracle run directory {}: {err}", path.display()),
            }
        }
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for OracleRunDir {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("oracle failure artifacts retained at {}", self.0.display());
        } else if let Err(err) = std::fs::remove_dir_all(&self.0) {
            eprintln!("cannot clean oracle artifacts {}: {err}", self.0.display());
        }
    }
}

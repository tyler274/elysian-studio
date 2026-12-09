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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_requested_plate_does_not_use_another_gcode() {
        let run = OracleRunDir::new("missing-plate-regression");
        std::fs::write(run.path().join("plate_1.gcode"), "wrong plate").unwrap();
        assert_eq!(find_gcode_for_plate(run.path(), 2), None);
        std::fs::write(run.path().join("arbitrary.gcode"), "also wrong").unwrap();
        assert_eq!(find_gcode_for_plate(run.path(), 3), None);
    }

    #[test]
    fn requested_plate_is_selected_exactly() {
        let run = OracleRunDir::new("exact-plate-regression");
        for plate in [1, 2, 3, 12] {
            std::fs::write(run.path().join(format!("plate_{plate}.gcode")), "G1").unwrap();
        }
        assert_eq!(
            find_gcode_for_plate(run.path(), 2),
            Some(run.path().join("plate_2.gcode"))
        );
        std::fs::create_dir(run.path().join("plate_4.gcode")).unwrap();
        assert_eq!(find_gcode_for_plate(run.path(), 4), None);
    }

    #[test]
    fn repeated_run_names_have_isolated_directories() {
        let first = OracleRunDir::new("isolation-regression");
        std::fs::write(first.path().join("plate_1.gcode"), "first run").unwrap();
        let second = OracleRunDir::new("isolation-regression");
        assert_ne!(first.path(), second.path());
        assert_eq!(find_gcode_for_plate(second.path(), 1), None);
        let second_path = second.path().to_path_buf();
        drop(second);
        assert!(!second_path.exists());
        assert!(first.path().join("plate_1.gcode").is_file());
    }

    #[test]
    fn failed_run_retains_artifacts_for_diagnosis() {
        let mut path = PathBuf::new();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let run = OracleRunDir::new("failure-regression");
            path = run.path().to_path_buf();
            std::fs::write(path.join("evidence.gcode"), "failure evidence").unwrap();
            panic!("simulated comparator failure");
        }));
        assert!(result.is_err());
        assert_eq!(
            std::fs::read_to_string(path.join("evidence.gcode")).unwrap(),
            "failure evidence"
        );
        std::fs::remove_dir_all(path).unwrap();
    }
}

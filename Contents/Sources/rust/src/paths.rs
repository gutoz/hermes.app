use std::path::{Path, PathBuf};

/// `Contents/` inside the .app bundle (parent of MacOS/).
pub fn contents_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| {
            exe.parent()
                .and_then(|macos| macos.parent())
                .map(|contents| contents.to_path_buf())
        })
        .unwrap_or_else(|| PathBuf::from("Contents"))
}

pub fn config_path() -> PathBuf {
    contents_dir().join("config.plist")
}

pub fn resources_dir() -> PathBuf {
    contents_dir().join("Resources")
}

/// Each conversion creates Resources/Jobs/<slug>/.
pub fn jobs_dir() -> PathBuf {
    resources_dir().join("Jobs")
}

/// Per-job: schemas generated from that dictionary's front matter.
pub fn job_schemas_dir(job_dir: &Path) -> PathBuf {
    job_dir.join("schemas")
}

/// Per-job: raw sources (txt/pdf) + guides written for that dictionary.
pub fn job_references_dir(job_dir: &Path) -> PathBuf {
    job_dir.join("references")
}

pub fn job_extraction_guide_path(job_dir: &Path) -> PathBuf {
    job_references_dir(job_dir).join("extraction-guide.md")
}

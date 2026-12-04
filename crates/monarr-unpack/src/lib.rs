use async_trait::async_trait;
use monarr_core::config::UnpackConfig;
use monarr_core::{Module, ModuleId, MonarrError, Result};
use serde::Serialize;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;
use tracing::debug;

#[derive(Debug, Clone, Serialize)]
pub struct ExtractReport {
    pub archive: PathBuf,
    pub output_dir: PathBuf,
    pub extracted_files: Vec<PathBuf>,
}

#[derive(Clone)]
pub struct UnpackEngine {
    cfg: UnpackConfig,
}

impl UnpackEngine {
    pub fn new(cfg: UnpackConfig) -> Self {
        Self { cfg }
    }

    /// Safely extract a `.zip` archive into `dest_dir` with Zip-Slip path-traversal protection.
    pub fn extract_zip(archive_path: &Path, dest_dir: &Path) -> Result<ExtractReport> {
        fs::create_dir_all(dest_dir)?;
        let file = File::open(archive_path)?;
        let mut archive = zip::ZipArchive::new(file)
            .map_err(|e| MonarrError::Storage(format!("invalid zip archive: {e}")))?;

        let mut extracted_files = Vec::new();
        for i in 0..archive.len() {
            let mut entry = archive
                .by_index(i)
                .map_err(|e| MonarrError::Storage(e.to_string()))?;
            let Some(enclosed) = entry.enclosed_name() else {
                return Err(MonarrError::Policy(format!(
                    "rejected unsafe archive path entry '{}'",
                    entry.name()
                )));
            };
            let out_path = dest_dir.join(enclosed);
            if entry.is_dir() {
                fs::create_dir_all(&out_path)?;
            } else {
                if let Some(parent) = out_path.parent() {
                    fs::create_dir_all(parent)?;
                }
                let mut out_file = File::create(&out_path)?;
                io::copy(&mut entry, &mut out_file)?;
                extracted_files.push(out_path);
            }
        }

        Ok(ExtractReport {
            archive: archive_path.to_path_buf(),
            output_dir: dest_dir.to_path_buf(),
            extracted_files,
        })
    }

    pub async fn extract_to_staging(&self, archive_path: &Path) -> Result<ExtractReport> {
        let stem = archive_path
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "archive".into());
        let dest = self.cfg.staging_dir.join(stem);
        let ext = archive_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();

        if ext == "zip" {
            let src = archive_path.to_path_buf();
            return tokio::task::spawn_blocking(move || Self::extract_zip(&src, &dest))
                .await
                .map_err(|e| MonarrError::Internal(e.to_string()))?;
        }

        tokio::fs::create_dir_all(&dest).await?;
        let (bin, args): (&str, Vec<String>) = match ext.as_str() {
            "rar" => (
                &self.cfg.unrar_bin,
                vec![
                    "x".into(),
                    "-o+".into(),
                    archive_path.to_string_lossy().to_string(),
                    format!("{}/", dest.display()),
                ],
            ),
            "7z" => (
                &self.cfg.sevenzip_bin,
                vec![
                    "x".into(),
                    "-y".into(),
                    format!("-o{}", dest.display()),
                    archive_path.to_string_lossy().to_string(),
                ],
            ),
            other => {
                return Err(MonarrError::Storage(format!(
                    "unsupported archive extension '.{other}'"
                )));
            }
        };

        let status = tokio::process::Command::new(bin)
            .args(&args)
            .status()
            .await
            .map_err(|e| MonarrError::Storage(format!("failed to invoke '{bin}': {e}")))?;
        if !status.success() {
            return Err(MonarrError::Storage(format!(
                "extractor '{bin}' exited with {status}"
            )));
        }

        let mut extracted_files = Vec::new();
        let mut entries = tokio::fs::read_dir(&dest).await?;
        while let Some(entry) = entries.next_entry().await? {
            if entry.file_type().await.is_ok_and(|t| t.is_file()) {
                extracted_files.push(entry.path());
            }
        }
        Ok(ExtractReport {
            archive: archive_path.to_path_buf(),
            output_dir: dest,
            extracted_files,
        })
    }
}

#[async_trait]
impl Module for UnpackEngine {
    fn id(&self) -> ModuleId {
        ModuleId::Unpack
    }

    fn display_name(&self) -> &'static str {
        "Archive Extractor (Unpackerr)"
    }

    fn description(&self) -> &'static str {
        "Hardlink-safe ZIP/RAR/7z archive extraction into staging with post-import cleanup"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        debug!(staging = %self.cfg.staging_dir.display(), "unpack module active");
        cancel.cancelled().await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::tempdir;

    #[test]
    fn extracts_zip_archive_safely() {
        let dir = tempdir().unwrap();
        let zip_path = dir.path().join("release.zip");
        {
            let f = File::create(&zip_path).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            zw.start_file("video.mkv", zip::write::SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"extracted payload").unwrap();
            zw.finish().unwrap();
        }
        let out_dir = dir.path().join("out");
        let rep = UnpackEngine::extract_zip(&zip_path, &out_dir).unwrap();
        assert_eq!(rep.extracted_files.len(), 1);
        assert_eq!(
            fs::read(&rep.extracted_files[0]).unwrap(),
            b"extracted payload"
        );
    }
}

//! Process-scoped authorization for one reviewed movie acquisition.
//! A caller cannot supply the permit as a tag, category or request field.
use crate::{MonarrError, Result};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::OnceLock,
};

pub const OWNER_KEY: &str = "movie_owner:scope:v1";
pub const CLAIM_KEY: &str = "movie_owner:claim:v1";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MovieSelection {
    Missing,
    Cutoff,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MovieOwner {
    pub selection: MovieSelection,
    pub item_id: String,
    pub root: PathBuf,
    pub instance_id: String,
    pub category: String,
    pub save_path: PathBuf,
    pub generation: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct MovieClaim {
    #[serde(flatten)]
    pub owner: MovieOwner,
    pub job_id: String,
    pub info_hash: String,
}

pub fn denied() -> MonarrError {
    MonarrError::Policy(
        "exclusive movie acquisition requires the reviewed owner, route and unused claim".into(),
    )
}

pub fn current() -> Result<Option<&'static MovieOwner>> {
    static SCOPE: OnceLock<std::result::Result<Option<MovieOwner>, ()>> = OnceLock::new();
    match SCOPE.get_or_init(|| match std::env::var("MONARR_MOVIE_OWNER") {
        Err(std::env::VarError::NotPresent) => Ok(None),
        Ok(value) => serde_json::from_str::<MovieOwner>(&value)
            .ok()
            .filter(MovieOwner::valid)
            .map(Some)
            .ok_or(()),
        Err(_) => Err(()),
    }) {
        Ok(value) => Ok(value.as_ref()),
        Err(_) => Err(MonarrError::Config("invalid MONARR_MOVIE_OWNER".into())),
    }
}

fn overlaps(path: &Path, other: &Path) -> bool {
    path.starts_with(other) || other.starts_with(path)
}

impl MovieOwner {
    fn valid(&self) -> bool {
        let path = |p: &Path| {
            p.is_absolute()
                && p.parent().is_some_and(|v| v.parent().is_some())
                && p.to_str().is_some_and(|s| {
                    !s.contains(['\\', '\0'])
                        && s.split('/').skip(1).all(|c| !matches!(c, "" | "." | ".."))
                })
        };
        self.generation.len() == 32
            && self
                .generation
                .bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
            && !self.item_id.is_empty()
            && self.item_id.trim() == self.item_id
            && !self.item_id.chars().any(char::is_control)
            && crate::config::is_valid_instance_id(&self.instance_id)
            && !self.category.is_empty()
            && self.category.as_bytes()[0].is_ascii_alphanumeric()
            && self
                .category
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
            && path(&self.root)
            && path(&self.save_path)
            && !overlaps(&self.root, &self.save_path)
    }

    pub fn reserved(&self, category: &str) -> bool {
        category
            .split(['\n', '\r', '/', '\\'])
            .any(|c| c.trim().eq_ignore_ascii_case(&self.category))
    }

    pub fn overlaps(&self, path: &Path) -> bool {
        if path.as_os_str().is_empty() {
            return false;
        }
        let direct = |p: &Path| overlaps(p, &self.save_path) || overlaps(p, &self.root);
        if direct(path)
            || path
                .components()
                .any(|c| c == std::path::Component::ParentDir)
        {
            return true;
        }
        // Resolve existing ancestors, including a symlink above a proposed new path.
        for p in path.ancestors() {
            if let Ok(real) = p.canonicalize() {
                return path
                    .strip_prefix(p)
                    .map_or(true, |suffix| direct(&real.join(suffix)));
            }
        }
        false
    }

    pub fn check_dirs(&self) -> Result<()> {
        for path in [&self.root, &self.save_path] {
            if !path.is_dir() || path.canonicalize().ok().as_ref() != Some(path) {
                return Err(denied());
            }
        }
        Ok(())
    }

    // Only before the first submission. A completed import must survive restart.
    pub fn check_empty_destination(&self) -> Result<()> {
        self.check_dirs()?;
        for path in [&self.save_path, &self.root] {
            if path == &self.root && self.selection == MovieSelection::Cutoff {
                continue;
            }
            if std::fs::read_dir(path)
                .map_err(|_| denied())?
                .next()
                .is_some()
            {
                return Err(denied());
            }
        }
        Ok(())
    }
}

// Task-local scope is lost on spawn. Capture the bound job before handing work to the DB actor.
tokio::task_local! { static DISPATCH: String; }
pub async fn dispatch<F: std::future::Future>(job_id: String, operation: F) -> F::Output {
    DISPATCH.scope(job_id, operation).await
}
pub fn permitted(job_id: &str) -> bool {
    DISPATCH
        .try_with(|id| !id.is_empty() && id == job_id)
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scope_requires_disjoint_paths_and_unambiguous_category() {
        let mut owner = MovieOwner {
            selection: MovieSelection::Missing,
            item_id: "item".into(),
            root: "/movies/id".into(),
            instance_id: "qbittorrent".into(),
            category: "reserved".into(),
            save_path: "/jobs/id".into(),
            generation: "a".repeat(32),
        };
        assert!(owner.valid());
        assert!(owner.reserved("other\nRESERVED"));
        assert!(owner.overlaps(Path::new("/jobs/id/sub")));
        assert!(owner.overlaps(Path::new("/movies")));
        assert!(!owner.overlaps(Path::new("/jobs/identity")));
        for path in [
            "/movies/id",
            "/movies/id/sub",
            "/jobs/../id",
            "relative",
            "/",
        ] {
            owner.save_path = path.into();
            assert!(!owner.valid());
        }
    }
    #[tokio::test]
    async fn permit_expires_and_does_not_escape_to_another_task() {
        assert!(!permitted("id"));
        dispatch("id".into(), async {
            assert!(permitted("id"));
            assert!(!permitted("other"));
            assert!(!tokio::spawn(async { permitted("id") }).await.unwrap());
        })
        .await;
        assert!(!permitted("id"));
    }
}

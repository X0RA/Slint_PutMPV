use std::path::PathBuf;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::{config_dir, read_json_or_quarantine, write_atomic_compact};
use crate::putio::types::UnifiedDirectoryTree;

#[derive(Debug, Serialize, Deserialize, Default)]
pub struct FilesFile {
    #[serde(default)]
    pub tree: UnifiedDirectoryTree,
}

#[derive(Debug)]
pub struct FilesStore {
    path: PathBuf,
    cache: std::sync::Mutex<FilesFile>,
}

impl FilesStore {
    pub fn load() -> Result<Self> {
        let path = config_dir()?.join("files.json");
        let cache = read_json_or_quarantine(&path)?;
        Ok(Self {
            path,
            cache: std::sync::Mutex::new(cache),
        })
    }

    pub fn read_tree(&self) -> Result<UnifiedDirectoryTree> {
        Ok(self.cache.lock().unwrap().tree.clone())
    }

    pub fn write_tree(&self, tree: &UnifiedDirectoryTree) -> Result<()> {
        let mut cache = self.cache.lock().unwrap();
        let f = FilesFile { tree: tree.clone() };
        write_atomic_compact(&self.path, &f)?;
        *cache = f;
        Ok(())
    }

    pub fn clear(&self) -> Result<()> {
        let mut cache = self.cache.lock().unwrap();
        match std::fs::remove_file(&self.path) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        };
        *cache = FilesFile::default();
        Ok(())
    }

    pub fn path(&self) -> PathBuf {
        self.path.clone()
    }
}

use std::path::PathBuf;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::{config_dir, read_json_or_quarantine, write_atomic_compact};
use crate::putio::types::{DirectoryNode, PutIoFile, UnifiedDirectoryTree};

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
    #[cfg(test)]
    pub(crate) fn for_test(path: PathBuf) -> Self {
        Self {
            path,
            cache: Default::default(),
        }
    }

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

    /// Look up a file in the cached tree, along with the names of the folders it is in.
    pub fn find_file(&self, id: u64) -> Option<(PutIoFile, Vec<String>)> {
        fn walk<'a>(
            node: &'a DirectoryNode,
            id: u64,
            path: &mut Vec<&'a str>,
        ) -> Option<&'a PutIoFile> {
            if let Some(file) = node.files.iter().find(|f| f.id == id) {
                return Some(file);
            }
            for child in &node.children {
                path.push(child.file.as_ref().map_or("", |f| f.name.as_str()));
                if let Some(file) = walk(child, id, path) {
                    return Some(file);
                }
                path.pop();
            }
            None
        }
        let cache = self.cache.lock().unwrap();
        let mut path = Vec::new();
        let file = walk(&cache.tree.root, id, &mut path)?.clone();
        Some((file, path.into_iter().map(str::to_owned).collect()))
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

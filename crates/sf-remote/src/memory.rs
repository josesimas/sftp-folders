//! An in-memory [`RemoteFs`], for tests of the layers above the backends.
//!
//! Several handles can share one tree, each with its own "connection", so a
//! test can kill one handle and connect another to the same data, the way a
//! reconnect to a real server behaves.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use async_trait::async_trait;

use crate::{
    DirEntry, FileKind, Metadata, OpenOptions, RemoteError, RemoteFile, RemoteFs, Result, SetAttrs,
    Space,
};

#[derive(Debug, Clone)]
enum Node {
    Dir,
    File { data: Vec<u8>, modified: SystemTime },
}

#[derive(Debug, Default)]
struct Tree {
    /// Absolute path to node. The root `/` is implicit.
    nodes: BTreeMap<String, Node>,
}

impl Tree {
    fn get(&self, path: &str) -> Option<Node> {
        if path == "/" {
            Some(Node::Dir)
        } else {
            self.nodes.get(path).cloned()
        }
    }

    fn parent_is_dir(&self, path: &str) -> bool {
        matches!(self.get(parent(path)), Some(Node::Dir))
    }

    fn children(&self, dir: &str) -> impl Iterator<Item = (&String, &Node)> {
        let prefix = if dir == "/" {
            "/".to_owned()
        } else {
            format!("{dir}/")
        };
        self.nodes.iter().filter(move |(path, _)| {
            path.strip_prefix(&prefix)
                .is_some_and(|rest| !rest.is_empty() && !rest.contains('/'))
        })
    }
}

fn parent(path: &str) -> &str {
    match path.rfind('/') {
        Some(0) | None => "/",
        Some(i) => &path[..i],
    }
}

fn name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn metadata(node: &Node) -> Metadata {
    match node {
        Node::Dir => Metadata {
            kind: FileKind::Dir,
            size: 0,
            modified: None,
            accessed: None,
            permissions: Some(0o755),
        },
        Node::File { data, modified } => Metadata {
            kind: FileKind::File,
            size: data.len() as u64,
            modified: Some(*modified),
            accessed: None,
            permissions: Some(0o644),
        },
    }
}

/// Handle to a shared in-memory tree.
#[derive(Debug)]
pub struct MemoryFs {
    tree: Arc<Mutex<Tree>>,
    connected: Arc<AtomicBool>,
    /// Calls that reached the "server", for asserting on caching.
    requests: Arc<AtomicUsize>,
}

impl Default for MemoryFs {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryFs {
    pub fn new() -> Self {
        Self {
            tree: Arc::default(),
            connected: Arc::new(AtomicBool::new(true)),
            requests: Arc::default(),
        }
    }

    /// A new connection to the same data.
    pub fn reconnect(&self) -> Self {
        Self {
            tree: self.tree.clone(),
            connected: Arc::new(AtomicBool::new(true)),
            requests: self.requests.clone(),
        }
    }

    /// Drops this connection: every later call fails with `Disconnected`.
    pub fn kill(&self) {
        self.connected.store(false, Ordering::SeqCst);
    }

    /// A switch that kills this connection, usable after the handle has been
    /// handed off.
    pub fn kill_switch(&self) -> Arc<AtomicBool> {
        self.connected.clone()
    }

    /// Number of calls served so far, across all connections to this data.
    pub fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }

    fn tree(&self) -> Result<std::sync::MutexGuard<'_, Tree>> {
        check(&self.connected)?;
        self.requests.fetch_add(1, Ordering::SeqCst);
        Ok(self.tree.lock().unwrap())
    }
}

fn check(connected: &AtomicBool) -> Result<()> {
    if connected.load(Ordering::SeqCst) {
        Ok(())
    } else {
        Err(RemoteError::Disconnected("connection killed".into()))
    }
}

#[async_trait]
impl RemoteFs for MemoryFs {
    fn initial_dir(&self) -> &str {
        "/"
    }

    fn is_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    async fn stat(&self, path: &str) -> Result<Metadata> {
        let tree = self.tree()?;
        tree.get(path)
            .map(|n| metadata(&n))
            .ok_or(RemoteError::NotFound)
    }

    async fn list(&self, path: &str) -> Result<Vec<DirEntry>> {
        let tree = self.tree()?;
        match tree.get(path) {
            None => Err(RemoteError::NotFound),
            Some(Node::File { .. }) => Err(RemoteError::NotADirectory),
            Some(Node::Dir) => Ok(tree
                .children(path)
                .map(|(p, node)| DirEntry {
                    name: name(p).to_owned(),
                    metadata: metadata(node),
                })
                .collect()),
        }
    }

    async fn open(&self, path: &str, options: OpenOptions) -> Result<Box<dyn RemoteFile>> {
        let mut tree = self.tree()?;
        match tree.get(path) {
            Some(Node::Dir) => return Err(RemoteError::IsADirectory),
            Some(Node::File { .. }) if options.create_new => {
                return Err(RemoteError::AlreadyExists);
            }
            Some(Node::File { .. }) => {
                if options.truncate {
                    tree.nodes.insert(
                        path.to_owned(),
                        Node::File {
                            data: Vec::new(),
                            modified: SystemTime::now(),
                        },
                    );
                }
            }
            None if options.create || options.create_new => {
                if !tree.parent_is_dir(path) {
                    return Err(RemoteError::NotFound);
                }
                tree.nodes.insert(
                    path.to_owned(),
                    Node::File {
                        data: Vec::new(),
                        modified: SystemTime::now(),
                    },
                );
            }
            None => return Err(RemoteError::NotFound),
        }
        Ok(Box::new(MemoryFile {
            path: path.to_owned(),
            tree: self.tree.clone(),
            connected: self.connected.clone(),
            requests: self.requests.clone(),
        }))
    }

    async fn create_dir(&self, path: &str) -> Result<()> {
        let mut tree = self.tree()?;
        if tree.get(path).is_some() {
            return Err(RemoteError::AlreadyExists);
        }
        if !tree.parent_is_dir(path) {
            return Err(RemoteError::NotFound);
        }
        tree.nodes.insert(path.to_owned(), Node::Dir);
        Ok(())
    }

    async fn remove_dir(&self, path: &str) -> Result<()> {
        let mut tree = self.tree()?;
        match tree.get(path) {
            None => Err(RemoteError::NotFound),
            Some(Node::File { .. }) => Err(RemoteError::NotADirectory),
            Some(Node::Dir) if tree.children(path).next().is_some() => {
                Err(RemoteError::DirectoryNotEmpty)
            }
            Some(Node::Dir) => {
                tree.nodes.remove(path);
                Ok(())
            }
        }
    }

    async fn remove_file(&self, path: &str) -> Result<()> {
        let mut tree = self.tree()?;
        match tree.get(path) {
            None => Err(RemoteError::NotFound),
            Some(Node::Dir) => Err(RemoteError::IsADirectory),
            Some(Node::File { .. }) => {
                tree.nodes.remove(path);
                Ok(())
            }
        }
    }

    async fn rename(&self, from: &str, to: &str, replace: bool) -> Result<()> {
        let mut tree = self.tree()?;
        if tree.get(from).is_none() {
            return Err(RemoteError::NotFound);
        }
        if tree.get(to).is_some() && !replace {
            return Err(RemoteError::AlreadyExists);
        }
        if !tree.parent_is_dir(to) {
            return Err(RemoteError::NotFound);
        }
        // Move the node and everything beneath it.
        let below = format!("{from}/");
        let moved: Vec<String> = tree
            .nodes
            .keys()
            .filter(|p| *p == from || p.starts_with(&below))
            .cloned()
            .collect();
        tree.nodes.remove(to);
        for old in moved {
            let node = tree.nodes.remove(&old).unwrap();
            tree.nodes
                .insert(format!("{to}{}", &old[from.len()..]), node);
        }
        Ok(())
    }

    async fn set_attrs(&self, path: &str, attrs: SetAttrs) -> Result<()> {
        let mut tree = self.tree()?;
        match tree.nodes.get_mut(path) {
            Some(Node::File { data, modified }) => {
                if let Some(size) = attrs.size {
                    data.resize(size as usize, 0);
                }
                if let Some(time) = attrs.modified {
                    *modified = time;
                }
                Ok(())
            }
            Some(Node::Dir) => Ok(()),
            None if path == "/" => Ok(()),
            None => Err(RemoteError::NotFound),
        }
    }

    async fn space(&self, _path: &str) -> Result<Option<Space>> {
        check(&self.connected)?;
        Ok(None)
    }

    async fn disconnect(&self) {
        self.kill();
    }
}

struct MemoryFile {
    path: String,
    tree: Arc<Mutex<Tree>>,
    connected: Arc<AtomicBool>,
    requests: Arc<AtomicUsize>,
}

impl MemoryFile {
    fn with_data<T>(&self, f: impl FnOnce(&mut Vec<u8>, &mut SystemTime) -> T) -> Result<T> {
        check(&self.connected)?;
        self.requests.fetch_add(1, Ordering::SeqCst);
        let mut tree = self.tree.lock().unwrap();
        match tree.nodes.get_mut(&self.path) {
            Some(Node::File { data, modified }) => Ok(f(data, modified)),
            // Deleted or replaced by a directory while open.
            _ => Err(RemoteError::NotFound),
        }
    }
}

#[async_trait]
impl RemoteFile for MemoryFile {
    async fn read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        self.with_data(|data, _| {
            let start = (offset as usize).min(data.len());
            let end = start.saturating_add(len).min(data.len());
            data[start..end].to_vec()
        })
    }

    async fn write_at(&self, offset: u64, bytes: &[u8]) -> Result<()> {
        self.with_data(|data, modified| {
            let end = offset as usize + bytes.len();
            if data.len() < end {
                data.resize(end, 0);
            }
            data[offset as usize..end].copy_from_slice(bytes);
            *modified = SystemTime::now();
        })
    }

    async fn stat(&self) -> Result<Metadata> {
        self.with_data(|data, modified| {
            metadata(&Node::File {
                data: data.clone(),
                modified: *modified,
            })
        })
    }

    async fn set_len(&self, len: u64) -> Result<()> {
        self.with_data(|data, _| data.resize(len as usize, 0))
    }

    async fn sync(&self) -> Result<()> {
        check(&self.connected)
    }

    async fn close(&self) -> Result<()> {
        Ok(())
    }
}

use sf_remote::{RemoteError, Result, join_path};

/// A path inside the drive: empty for the root, otherwise a server folder
/// name followed by the path on that server.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct VPath {
    parts: Vec<String>,
}

impl VPath {
    pub fn root() -> Self {
        Self { parts: Vec::new() }
    }

    /// Parses a path with `/` or `\` separators. Repeated and trailing
    /// separators are ignored. `.` and `..` are rejected rather than
    /// resolved: the OS resolves them before a filesystem sees the path, so
    /// one arriving here is not a path to honour.
    pub fn parse(path: &str) -> Result<Self> {
        let mut parts = Vec::new();
        for part in path.split(['/', '\\']) {
            match part {
                "" => {}
                "." | ".." => return Err(RemoteError::NotFound),
                part => parts.push(part.to_owned()),
            }
        }
        Ok(Self { parts })
    }

    pub fn is_root(&self) -> bool {
        self.parts.is_empty()
    }

    /// True for a server folder itself (a direct child of the root).
    pub fn is_server(&self) -> bool {
        self.parts.len() == 1
    }

    /// The server folder this path is in, if it is not the root.
    pub fn server(&self) -> Option<&str> {
        self.parts.first().map(String::as_str)
    }

    /// Components below the server folder.
    pub fn rel(&self) -> &[String] {
        self.parts.get(1..).unwrap_or(&[])
    }

    /// Last component; `None` for the root.
    pub fn name(&self) -> Option<&str> {
        self.parts.last().map(String::as_str)
    }

    /// The containing directory; the root is its own parent.
    pub fn parent(&self) -> Self {
        let mut parts = self.parts.clone();
        parts.pop();
        Self { parts }
    }

    pub fn join(&self, name: &str) -> Self {
        let mut parts = self.parts.clone();
        parts.push(name.to_owned());
        Self { parts }
    }

    /// The path on the server, given the directory the server folder maps to.
    pub(crate) fn remote(&self, base: &str) -> String {
        self.rel()
            .iter()
            .fold(base.to_owned(), |dir, name| join_path(&dir, name))
    }
}

impl std::fmt::Display for VPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "/{}", self.parts.join("/"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_both_separators() {
        assert!(VPath::parse("").unwrap().is_root());
        assert!(VPath::parse("\\").unwrap().is_root());
        assert!(VPath::parse("//").unwrap().is_root());

        let p = VPath::parse("\\Work\\dir/file.txt\\").unwrap();
        assert_eq!(p.server(), Some("Work"));
        assert_eq!(p.rel(), ["dir", "file.txt"]);
        assert_eq!(p.name(), Some("file.txt"));
        assert_eq!(p.to_string(), "/Work/dir/file.txt");
        assert!(!p.is_server() && VPath::parse("/Work").unwrap().is_server());
    }

    #[test]
    fn rejects_dot_components() {
        assert_eq!(VPath::parse("/Work/../etc"), Err(RemoteError::NotFound));
        assert_eq!(VPath::parse("/Work/./a"), Err(RemoteError::NotFound));
        assert!(VPath::parse("/Work/.hidden/..x").is_ok());
    }

    #[test]
    fn parent_join_and_remote() {
        let p = VPath::parse("/Work/a/b").unwrap();
        assert_eq!(p.parent(), VPath::parse("/Work/a").unwrap());
        assert_eq!(VPath::root().parent(), VPath::root());
        assert_eq!(p.parent().join("c").to_string(), "/Work/a/c");

        assert_eq!(p.remote("/home/me"), "/home/me/a/b");
        assert_eq!(p.remote("/"), "/a/b");
        assert_eq!(
            VPath::parse("/Work").unwrap().remote("/home/me"),
            "/home/me"
        );
    }
}

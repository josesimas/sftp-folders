use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{ConfigError, Profile};

const FORMAT_VERSION: u32 = 1;

#[derive(Debug, Default, Serialize, Deserialize)]
struct ConfigFile {
    #[serde(default)]
    version: u32,
    #[serde(default, rename = "profile", skip_serializing_if = "Vec::is_empty")]
    profiles: Vec<Profile>,
}

/// The set of connection profiles, backed by one TOML file.
///
/// Mutating methods change memory only; call [`ConfigStore::save`] to persist.
#[derive(Debug)]
pub struct ConfigStore {
    path: PathBuf,
    profiles: Vec<Profile>,
}

impl ConfigStore {
    /// The per-user config file, e.g. `%APPDATA%\sftp-folders\config\config.toml`.
    pub fn default_path() -> Result<PathBuf, ConfigError> {
        let dirs = directories::ProjectDirs::from("", "", "sftp-folders")
            .ok_or(ConfigError::NoConfigDir)?;
        Ok(dirs.config_dir().join("config.toml"))
    }

    /// Loads `path`. A missing file is an empty store, not an error.
    pub fn load(path: impl Into<PathBuf>) -> Result<Self, ConfigError> {
        let path = path.into();
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self {
                    path,
                    profiles: Vec::new(),
                });
            }
            Err(source) => return Err(ConfigError::Read { path, source }),
        };

        let file: ConfigFile = toml::from_str(&text).map_err(|source| ConfigError::Parse {
            path: path.clone(),
            source: Box::new(source),
        })?;

        // Reject a hand-edited file with bad or clashing entries up front
        // rather than mounting a drive with folders that cannot exist.
        let mut store = Self {
            path,
            profiles: Vec::with_capacity(file.profiles.len()),
        };
        for profile in file.profiles {
            store.add(profile)?;
        }
        Ok(store)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn profiles(&self) -> &[Profile] {
        &self.profiles
    }

    /// Looks a profile up by folder name, ignoring case as Windows does.
    pub fn get(&self, name: &str) -> Option<&Profile> {
        self.index_of(name).map(|i| &self.profiles[i])
    }

    pub fn get_by_id(&self, id: &str) -> Option<&Profile> {
        self.profiles.iter().find(|p| p.id == id)
    }

    pub fn add(&mut self, profile: Profile) -> Result<(), ConfigError> {
        profile.validate()?;
        if self.get(&profile.name).is_some() {
            return Err(ConfigError::DuplicateName(profile.name));
        }
        if self.get_by_id(&profile.id).is_some() {
            return Err(ConfigError::InvalidProfile(format!(
                "duplicate id {}",
                profile.id
            )));
        }
        self.profiles.push(profile);
        Ok(())
    }

    /// Replaces the profile with the same id, which may also rename it.
    pub fn update(&mut self, profile: Profile) -> Result<(), ConfigError> {
        profile.validate()?;
        let index = self
            .profiles
            .iter()
            .position(|p| p.id == profile.id)
            .ok_or_else(|| ConfigError::NotFound(profile.name.clone()))?;
        if let Some(other) = self.index_of(&profile.name)
            && other != index
        {
            return Err(ConfigError::DuplicateName(profile.name));
        }
        self.profiles[index] = profile;
        Ok(())
    }

    pub fn rename(&mut self, old: &str, new: &str) -> Result<(), ConfigError> {
        let index = self
            .index_of(old)
            .ok_or_else(|| ConfigError::NotFound(old.to_owned()))?;
        let mut profile = self.profiles[index].clone();
        profile.name = new.to_owned();
        self.update(profile)
    }

    pub fn remove(&mut self, name: &str) -> Result<Profile, ConfigError> {
        let index = self
            .index_of(name)
            .ok_or_else(|| ConfigError::NotFound(name.to_owned()))?;
        Ok(self.profiles.remove(index))
    }

    /// Writes the file atomically: a crash mid-save leaves the old file intact.
    pub fn save(&self) -> Result<(), ConfigError> {
        let file = ConfigFile {
            version: FORMAT_VERSION,
            profiles: self.profiles.clone(),
        };
        let text = toml::to_string_pretty(&file)?;

        let write_err = |path: &Path| {
            let path = path.to_owned();
            move |source| ConfigError::Write { path, source }
        };

        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir).map_err(write_err(dir))?;
        }
        let tmp = self.path.with_extension("toml.tmp");
        {
            let mut f = fs::File::create(&tmp).map_err(write_err(&tmp))?;
            f.write_all(text.as_bytes()).map_err(write_err(&tmp))?;
            f.sync_all().map_err(write_err(&tmp))?;
        }
        fs::rename(&tmp, &self.path).map_err(write_err(&self.path))
    }

    fn index_of(&self, name: &str) -> Option<usize> {
        let wanted = name.to_lowercase();
        self.profiles
            .iter()
            .position(|p| p.name.to_lowercase() == wanted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FtpSecurity, Protocol, SftpAuth};

    fn sftp(name: &str) -> Profile {
        let mut p = Profile::new(name, Protocol::Sftp, "example.com");
        p.username = "me".into();
        p
    }

    #[test]
    fn missing_file_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::load(dir.path().join("nope.toml")).unwrap();
        assert!(store.profiles().is_empty());
    }

    #[test]
    fn round_trips_through_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("config.toml");

        let mut key = sftp("Keyed");
        key.port = Some(2222);
        key.initial_path = Some("/srv/www".into());
        key.sftp.auth = SftpAuth::PublicKey {
            key_path: "C:/keys/id_ed25519".into(),
        };
        let mut ftps = Profile::new("Files", Protocol::Ftp, "ftp.example.com");
        ftps.ftp.security = FtpSecurity::Explicit;
        ftps.ftp.passive = false;
        ftps.save_secret = false;

        let mut store = ConfigStore::load(&path).unwrap();
        store.add(key.clone()).unwrap();
        store.add(ftps.clone()).unwrap();
        store.save().unwrap();

        let loaded = ConfigStore::load(&path).unwrap();
        assert_eq!(loaded.profiles(), &[key, ftps]);
        assert!(!path.with_extension("toml.tmp").exists());
    }

    #[test]
    fn names_are_unique_ignoring_case() {
        let mut store = ConfigStore::load("unused.toml").unwrap();
        store.add(sftp("Work")).unwrap();
        assert!(matches!(
            store.add(sftp("work")),
            Err(ConfigError::DuplicateName(_))
        ));
        assert!(store.get("WORK").is_some());
    }

    #[test]
    fn rename_update_remove() {
        let mut store = ConfigStore::load("unused.toml").unwrap();
        store.add(sftp("a")).unwrap();
        store.add(sftp("b")).unwrap();

        assert!(matches!(
            store.rename("a", "B"),
            Err(ConfigError::DuplicateName(_))
        ));
        assert!(store.rename("a", "bad/name").is_err());
        store.rename("a", "A").unwrap(); // case-only rename of itself is fine
        store.rename("A", "c").unwrap();
        assert!(store.get("a").is_none());

        let mut c = store.get("c").unwrap().clone();
        c.host = "other.example.com".into();
        store.update(c).unwrap();
        assert_eq!(store.get("c").unwrap().host, "other.example.com");

        assert!(matches!(
            store.update(sftp("ghost")),
            Err(ConfigError::NotFound(_))
        ));

        store.remove("c").unwrap();
        assert!(matches!(store.remove("c"), Err(ConfigError::NotFound(_))));
        assert_eq!(store.profiles().len(), 1);
    }

    #[test]
    fn minimal_hand_written_file_gets_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            r#"
[[profile]]
id = "1"
name = "box"
protocol = "sftp"
host = "10.0.0.5"
username = "root"
"#,
        )
        .unwrap();
        let store = ConfigStore::load(&path).unwrap();
        let p = store.get("box").unwrap();
        assert_eq!(p.effective_port(), 22);
        assert_eq!(p.sftp.auth, SftpAuth::Password);
        assert!(p.save_secret && p.ftp.passive);
    }

    #[test]
    fn rejects_corrupt_and_invalid_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");

        fs::write(&path, "this is not toml [").unwrap();
        assert!(matches!(
            ConfigStore::load(&path),
            Err(ConfigError::Parse { .. })
        ));

        fs::write(
            &path,
            "[[profile]]\nid='1'\nname='a:b'\nprotocol='ftp'\nhost='h'\n",
        )
        .unwrap();
        assert!(matches!(
            ConfigStore::load(&path),
            Err(ConfigError::InvalidName { .. })
        ));
    }
}

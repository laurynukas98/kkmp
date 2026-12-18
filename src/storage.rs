use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::playlist::Playlist;

/// The platform's per-user config home: `%APPDATA%\kkmp` on Windows (Roaming
/// AppData is where Windows apps keep per-user settings; `HOME` is usually
/// unset there, which once sent playlists into the terminal's working
/// directory), `$HOME/.config/kkmp` elsewhere.
fn config_home() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        for var in ["APPDATA", "USERPROFILE"] {
            if let Ok(dir) = std::env::var(var) {
                if !dir.is_empty() {
                    return Some(PathBuf::from(dir).join("kkmp"));
                }
            }
        }
    }
    #[cfg(not(windows))]
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            return Some(PathBuf::from(home).join(".config").join("kkmp"));
        }
    }
    None
}

/// Where playlists are persisted.
///
/// Precedence: `$KKMP_HOME` > `$XDG_CONFIG_HOME/kkmp` > platform config home
/// (`%APPDATA%\kkmp` on Windows, `~/.config/kkmp` elsewhere) >
/// `./.kkmp/playlists` (last one keeps the tool usable without touching the
/// user's home directory).
pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn open() -> Result<Self> {
        let dir = Self::default_dir();
        Self::open_at(dir)
    }

    pub fn open_at(dir: impl Into<PathBuf>) -> Result<Self> {
        let dir = dir.into();
        fs::create_dir_all(&dir)?;
        Ok(Self { dir })
    }

    /// Where playlists live when --config is not given.
    pub fn default_dir() -> PathBuf {
        if let Ok(h) = std::env::var("KKMP_HOME") {
            if !h.is_empty() {
                return PathBuf::from(h).join("playlists");
            }
        }
        if let Ok(x) = std::env::var("XDG_CONFIG_HOME") {
            if !x.is_empty() {
                return PathBuf::from(x).join("kkmp").join("playlists");
            }
        }
        if let Some(home) = config_home() {
            return home.join("playlists");
        }
        PathBuf::from(".kkmp").join("playlists")
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn file_for(&self, name: &str) -> PathBuf {
        self.dir.join(Self::sanitize(name)).with_extension("json")
    }

    /// Turn a playlist name into a safe file name.
    pub fn sanitize(name: &str) -> String {
        let mut out = String::new();
        for c in name.trim().chars() {
            if c.is_alphanumeric() || c == ' ' || c == '-' || c == '_' {
                out.push(c);
            } else {
                out.push('_');
            }
        }
        let out = out.trim_matches(' ');
        if out.is_empty() {
            return String::from("playlist");
        }
        out.chars().take(80).collect()
    }

    pub fn exists(&self, name: &str) -> bool {
        self.file_for(name).exists()
    }

    /// List saved playlist names, sorted.
    pub fn list(&self) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let entry = match entry {
                Ok(e) => e,
                Err(_) => continue,
            };
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("json") {
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    names.push(stem.to_string());
                }
            }
        }
        names.sort_by_key(|a| a.to_lowercase());
        Ok(names)
    }

    pub fn load(&self, name: &str) -> Result<Playlist> {
        let path = self.file_for(name);
        let text = fs::read_to_string(&path)
            .map_err(|e| Error::Other(format!("cannot read playlist {name}: {e}")))?;
        let mut pl: Playlist = serde_json::from_str(&text)
            .map_err(|e| Error::Other(format!("invalid playlist file {}: {e}", path.display())))?;
        if pl.name.trim().is_empty() {
            pl.name = name.to_string();
        }
        Ok(pl)
    }

    /// Atomic write: write to a temp file, then rename.
    pub fn save(&self, pl: &Playlist) -> Result<PathBuf> {
        let path = self.file_for(&pl.name);
        let tmp = path.with_extension("json.tmp");
        let json = serde_json::to_string_pretty(pl)?;
        {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(json.as_bytes())?;
            f.flush()?;
        }
        if let Err(e) = fs::rename(&tmp, &path) {
            let _ = fs::remove_file(&tmp);
            return Err(Error::Io(e));
        }
        Ok(path)
    }

    pub fn delete(&self, name: &str) -> Result<()> {
        let path = self.file_for(name);
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Err(Error::Other(format!("no such playlist: {name}")))
            }
            Err(e) => Err(Error::Io(e)),
        }
    }

    pub fn rename(&self, old: &str, new: &str) -> Result<String> {
        let new = Self::sanitize(new);
        if new == Self::sanitize(old) {
            return Ok(old.to_string());
        }
        if self.exists(&new) {
            return Err(Error::Other(format!(
                "a playlist named {new} already exists"
            )));
        }
        let mut pl = self.load(old)?;
        pl.name = new.clone();
        // The new file is saved first: a write that fails (full or read-only
        // disk) must leave the original untouched - kkmp has no undo.
        self.save(&pl)?;
        self.delete(old)?;
        Ok(new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::track::Track;

    /// The config folder follows the platform home, never the terminal's
    /// working directory: a Windows box without $HOME used to land in ./.kkmp.
    #[test]
    fn default_dir_follows_the_platform_home() {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let dir = std::env::temp_dir().join(format!("kkmp_home_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        // The explicit override still wins over everything.
        std::env::set_var("KKMP_HOME", &dir);
        assert_eq!(Store::default_dir(), dir.join("playlists"));
        std::env::remove_var("KKMP_HOME");

        // Windows consults USERPROFILE after %APPDATA% as well, so "no home
        // at all" means removing both; leaving one behind would make the
        // last-resort branch unreachable on a runner that has it set.
        #[cfg(windows)]
        let vars = ["APPDATA", "USERPROFILE"];
        #[cfg(not(windows))]
        let vars = ["HOME"];
        let saved: Vec<(&str, Option<String>)> =
            vars.iter().map(|v| (*v, std::env::var(v).ok())).collect();
        let saved_xdg = std::env::var("XDG_CONFIG_HOME").ok();
        std::env::set_var(vars[0], &dir);
        std::env::remove_var("XDG_CONFIG_HOME");
        #[cfg(windows)]
        let want = dir.join("kkmp").join("playlists");
        #[cfg(not(windows))]
        let want = dir.join(".config").join("kkmp").join("playlists");
        assert_eq!(Store::default_dir(), want);

        // No home at all: the last-resort relative folder, not a panic.
        for v in vars {
            std::env::remove_var(v);
        }
        assert_eq!(
            Store::default_dir(),
            PathBuf::from(".kkmp").join("playlists")
        );

        for (var, val) in saved {
            match val {
                Some(value) => std::env::set_var(var, value),
                None => std::env::remove_var(var),
            }
        }
        match saved_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn tmp_store(tag: &str) -> Store {
        let dir = std::env::temp_dir().join(format!("kkmp_store_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        Store::open_at(dir).unwrap()
    }

    #[test]
    fn roundtrip_preserves_tracks() {
        let store = tmp_store("round");
        let mut pl = Playlist::new("Road Trip");
        pl.add(Track::new("/music/a.mp3"));
        let mut t = Track::new("/music/b.flac");
        t.title = Some("Second".into());
        t.artist = Some("B".into());
        t.set_duration(Some(std::time::Duration::from_millis(61_000)));
        pl.add(t);
        store.save(&pl).unwrap();

        let back = store.load("Road Trip").unwrap();
        assert_eq!(back.name, "Road Trip");
        assert_eq!(back.tracks.len(), 2);
        assert_eq!(back.tracks[1].title.as_deref(), Some("Second"));
        assert_eq!(back.tracks[1].duration_ms, Some(61_000));
        assert_eq!(back.total_duration(), std::time::Duration::from_secs(61));
        let _ = fs::remove_dir_all(store.dir());
    }

    #[test]
    fn list_is_sorted_and_unique() {
        let store = tmp_store("list");
        for n in ["Zeta", "alpha", "Mix 01"] {
            store.save(&Playlist::new(n)).unwrap();
        }
        let names = store.list().unwrap();
        assert_eq!(names, vec!["alpha", "Mix 01", "Zeta"]);
        let _ = fs::remove_dir_all(store.dir());
    }

    #[test]
    fn sanitize_blocks_path_traversal() {
        assert_eq!(Store::sanitize("../../etc/passwd"), "______etc_passwd");
        assert_eq!(Store::sanitize("  "), "playlist");
        assert_eq!(Store::sanitize("Mix/2024"), "Mix_2024");
        assert_eq!(Store::sanitize("rock-80s_top"), "rock-80s_top");
    }

    #[test]
    fn rename_moves_the_file() {
        let store = tmp_store("rename");
        let mut pl = Playlist::new("old");
        pl.add(Track::new("/x.mp3"));
        store.save(&pl).unwrap();
        let new = store.rename("old", "new").unwrap();
        assert_eq!(new, "new");
        assert!(!store.exists("old"));
        assert_eq!(store.load("new").unwrap().tracks.len(), 1);
        let _ = fs::remove_dir_all(store.dir());
    }

    /// A rename whose write fails must not take the original with it: the
    /// new file lands first, the old one is deleted only after that worked.
    #[test]
    fn a_failed_rename_write_keeps_the_original() {
        let store = tmp_store("rename-fail");
        let mut pl = Playlist::new("old");
        pl.add(Track::new("/x.mp3"));
        store.save(&pl).unwrap();

        // A directory parked on the target path makes the atomic write fail.
        fs::create_dir(store.dir().join("new.json")).unwrap();
        assert!(store.rename("old", "new").is_err());
        assert!(
            store.exists("old"),
            "the original must survive a failed rename"
        );
        let _ = fs::remove_dir_all(store.dir());
    }

    #[test]
    fn saving_the_same_name_twice_does_not_duplicate() {
        let store = tmp_store("dedupe");
        store.save(&Playlist::new("same")).unwrap();
        store.save(&Playlist::new("same")).unwrap();
        assert_eq!(store.list().unwrap().len(), 1);
        let _ = fs::remove_dir_all(store.dir());
    }
}

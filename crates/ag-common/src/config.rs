//! JSON config files, written atomically.

use std::fs;
use std::io;
use std::path::Path;

use serde::Serialize;
use serde::de::DeserializeOwned;

/// Loads a config file, falling back to `T::default()` when the file is
/// missing or broken (a broken file is kept as `<name>.broken`).
pub fn load<T: DeserializeOwned + Default>(path: &Path) -> T {
    match fs::read(path) {
        Ok(data) => match serde_json::from_slice(&data) {
            Ok(v) => v,
            Err(e) => {
                log::error!("failed to parse {}: {e}", path.display());
                let _ = fs::rename(path, path.with_extension("broken"));
                T::default()
            }
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => T::default(),
        Err(e) => {
            log::error!("failed to read {}: {e}", path.display());
            T::default()
        }
    }
}

/// Writes a config file through a temporary file and rename, so a crash never
/// leaves a truncated config behind.
pub fn save<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let data = serde_json::to_vec_pretty(value).map_err(io::Error::other)?;
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, data)?;
    fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
    #[serde(default)]
    struct Cfg {
        name: String,
        port: u16,
    }

    #[test]
    fn save_and_load() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sub/cfg.json");
        assert_eq!(load::<Cfg>(&p), Cfg::default());
        let c = Cfg { name: "studio".into(), port: 55056 };
        save(&p, &c).unwrap();
        assert_eq!(load::<Cfg>(&p), c);
        fs::write(&p, b"{not json").unwrap();
        assert_eq!(load::<Cfg>(&p), Cfg::default());
        assert!(p.with_extension("broken").exists());
    }
}

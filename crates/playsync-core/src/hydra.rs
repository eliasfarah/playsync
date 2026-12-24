//! Biblioteca do Hydra Launcher. O banco original pode estar em uso pelo launcher.
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::Mutex,
    time::SystemTime,
};

use crate::{config::Config, steam::GameSave};
use anyhow::Result;
use rusty_leveldb::{LdbIterator, DB};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    title: String,
    executable_path: PathBuf,
    wine_prefix_path: Option<PathBuf>,
    #[serde(default)]
    is_deleted: bool,
}

#[derive(Clone, Debug)]
pub struct Game {
    pub steam_id: u32,
    pub executable: PathBuf,
    pub prefix: PathBuf,
    pub runtime_prefix: PathBuf,
    pub title: String,
}

impl Game {
    // Reserva o bit superior para separar historico, filtros e sessoes da Steam.
    pub fn id(&self) -> u32 {
        self.steam_id | (1 << 31)
    }
}

fn read_library(root: &Path, home: Option<&Path>) -> Result<Vec<Game>> {
    let db_dir = root.join("hydra-db");
    // LevelDB cria LOCK, recupera logs e pode compactar durante open().
    // Trabalhar somente em copia privada, inclusive quando o Hydra esta fechado.
    let snapshot = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    for entry in fs::read_dir(&db_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let s = name.to_string_lossy();
        if entry.file_type()?.is_file()
            && (s == "CURRENT"
                || s.starts_with("MANIFEST-")
                || s.ends_with(".ldb")
                || s.ends_with(".sst")
                || s.ends_with(".log"))
        {
            fs::copy(entry.path(), snapshot.path().join(name))?;
        }
    }
    let mut db = DB::open(
        snapshot.path(),
        rusty_leveldb::Options {
            create_if_missing: false,
            ..Default::default()
        },
    )?;
    let mut iter = db.new_iter()?;
    let runtime_root = home
        .and_then(|home| Some(dirs::home_dir()?.join(root.strip_prefix(home).ok()?)))
        .unwrap_or_else(|| root.to_owned());
    let mut games = Vec::new();
    const KEY: &[u8] = b"!games!steam:";
    iter.seek(KEY);
    while let Some((key, value)) = iter.current() {
        let Some(suffix) = key.strip_prefix(KEY) else {
            break;
        };
        iter.advance();
        let Some(steam_id) = std::str::from_utf8(suffix)
            .ok()
            .and_then(|s| s.parse::<u32>().ok())
            .filter(|i| (1..1 << 31).contains(i))
        else {
            continue;
        };
        let Ok(record) = serde_json::from_slice::<Record>(&value) else {
            continue;
        };
        if record.is_deleted
            || !record.executable_path.is_absolute()
            || record
                .executable_path
                .file_name()
                .is_none_or(|name| name.eq_ignore_ascii_case("setup.exe"))
            || record.title.trim().is_empty()
        {
            continue;
        }
        let translate = |path: PathBuf| {
            if let (Some(home), Some(user)) = (home, dirs::home_dir()) {
                if let Ok(relative) = path.strip_prefix(user) {
                    return home.join(relative);
                }
            }
            path
        };
        let prefix = record
            .wine_prefix_path
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| {
                runtime_root
                    .join("wine-prefixes")
                    .join(steam_id.to_string())
            });
        games.push(Game {
            steam_id,
            title: record.title,
            executable: translate(record.executable_path),
            runtime_prefix: prefix.clone(),
            prefix: translate(prefix),
        });
    }
    Ok(games)
}

type Stamp = Vec<(PathBuf, u64, SystemTime)>;
fn stamp(dir: &Path) -> Result<Stamp> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        files.push((entry.path(), meta.len(), meta.modified()?));
    }
    files.sort();
    Ok(files)
}

pub fn library(config: &Config) -> Vec<Game> {
    // Compartilha a leitura entre o watcher e consultas de status.
    static CACHE: Mutex<Option<(Stamp, Vec<Game>)>> = Mutex::new(None);
    let home = config.hydra_home.as_deref();
    let Some(base) = home.map(|p| p.join(".config")).or_else(dirs::config_dir) else {
        return vec![];
    };
    let Some(root) = ["hydralauncher-native", "hydralauncher"]
        .map(|d| base.join(d))
        .into_iter()
        .find(|p| p.join("hydra-db/CURRENT").is_file())
    else {
        return vec![];
    };
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let db = root.join("hydra-db");
    if let Ok(version) = stamp(&db) {
        if cache.as_ref().is_none_or(|(old, _)| *old != version) {
            match std::panic::catch_unwind(|| read_library(&root, home)) {
                Ok(Ok(games)) => *cache = Some((version, games)),
                _ => tracing::warn!(?db, "falha ao ler copia da biblioteca Hydra"),
            }
        }
    }
    cache
        .as_ref()
        .filter(|(s, _)| s.first().is_some_and(|(p, _, _)| p.starts_with(&db)))
        .map(|(_, games)| {
            games
                .iter()
                .filter(|g| g.executable.is_file())
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

impl Game {
    pub(crate) fn saves(self) -> GameSave {
        let parent = self.executable.parent().expect("executavel absoluto");
        let install_dir =
            if parent.ends_with("platform/steam") || parent.ends_with("Binaries/Win64") {
                parent.ancestors().nth(2).unwrap_or(parent).to_owned()
            } else {
                parent.to_owned()
            };
        let users = self.prefix.join("drive_c/users");
        let profile = users.join("steamuser");
        let windows = self
            .executable
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"));
        let user = windows.then_some(profile.as_path());
        let manifest = crate::manifest::appid_index();
        let entry = manifest.get(&self.steam_id);
        let resolve = |restore| {
            entry
                .map(|e| {
                    crate::manifest::resolve_hydra(e, self.steam_id, user, &install_dir, restore)
                })
                .unwrap_or_default()
        };
        let mut save_paths = resolve(false);
        if windows {
            // Espelhos locais por jogo, inclusive quando o manifest so indica Steam Cloud.
            let id = self.steam_id.to_string();
            for base in [
                "AppData/Roaming/GSE Saves",
                "AppData/Roaming/Goldberg SteamEmu Saves",
            ] {
                let path = profile.join(base).join(&id).join("remote");
                if path.is_dir() {
                    save_paths.push(path)
                }
            }
            if let Ok(entries) = fs::read_dir(users.join("Public/Documents/Steam")) {
                for entry in entries.flatten() {
                    let path = entry.path().join(&id).join("remote");
                    if path.is_dir() {
                        save_paths.push(path)
                    }
                }
            }
        }
        // Alguns jogos Unreal gravam junto ao executavel, fora do prefixo.
        if save_paths.is_empty() && windows {
            let direct = install_dir.join("Saved/SaveGames");
            if direct.is_dir() {
                save_paths.push(direct);
            } else if install_dir.join("Engine").is_dir() {
                if let Ok(entries) = fs::read_dir(&install_dir) {
                    for entry in entries.flatten() {
                        let path = entry.path().join("Saved/SaveGames");
                        if path.is_dir() {
                            save_paths.push(path);
                        }
                    }
                }
            }
        }
        save_paths.sort();
        save_paths.dedup();
        let restore_fallback_paths = if save_paths.is_empty() {
            resolve(true)
        } else {
            vec![]
        };
        GameSave {
            app_id: self.id(),
            name: format!("{} [Hydra]", self.title),
            install_dir,
            save_paths,
            restore_fallback_paths,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_open_library_and_maps_sandbox_prefix() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join(".config/hydralauncher-native");
        fs::create_dir_all(&root).unwrap();
        let mut db = DB::open(root.join("hydra-db"), Default::default()).unwrap();
        let runtime = dirs::home_dir().unwrap().join("custom/pfx");
        let mut record = serde_json::json!({"title":"Example","executablePath":"/games/foo.exe","winePrefixPath":runtime});
        db.put(b"!games!steam:42", record.to_string().as_bytes())
            .unwrap();
        db.put(b"!games!steam:43", b"bad").unwrap();
        record["isDeleted"] = true.into();
        db.put(b"!games!steam:44", record.to_string().as_bytes())
            .unwrap();
        db.flush().unwrap();
        let games = read_library(&root, Some(temp.path())).unwrap();
        assert_eq!(games.len(), 1);
        assert_eq!(games[0].runtime_prefix, runtime);
        assert_eq!(games[0].prefix, temp.path().join("custom/pfx"));
        assert_eq!(games[0].id(), (1 << 31) + 42);
        db.put(b"still-open", b"ok").unwrap();
    }

    #[test]
    fn uses_only_matching_remote_then_unreal_fallback() {
        let temp = tempfile::tempdir().unwrap();
        let game = Game {
            steam_id: 42,
            executable: temp.path().join("platform/steam/play.exe"),
            prefix: temp.path().into(),
            runtime_prefix: temp.path().into(),
            title: "Example".into(),
        };
        let base = temp
            .path()
            .join("drive_c/users/steamuser/AppData/Roaming/GSE Saves");
        let path = base.join("42/remote");
        fs::create_dir_all(base.join("43/remote")).unwrap();
        fs::create_dir_all(&path).unwrap();
        assert_eq!(game.clone().saves().save_paths, vec![path.clone()]);
        fs::remove_dir(path).unwrap();
        fs::create_dir(temp.path().join("Engine")).unwrap();
        let saves = temp.path().join("Project/Saved/SaveGames");
        fs::create_dir_all(&saves).unwrap();
        assert_eq!(game.saves().save_paths, vec![saves]);
    }
}

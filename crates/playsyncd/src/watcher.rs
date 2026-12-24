//! Gatilho de sincronizacao: detecta jogos abrindo/fechando via `/proc`.
//!
//! Tentativa anterior: observar `~/.steam/registry.vdf` (chave `RunningAppID`)
//! via inotify. Testado ao vivo contra uma instalacao real da Steam e
//! descartado — nesta versao do client (Steam Runtime com pressure-vessel),
//! abrir e fechar um jogo nao gera nenhuma escrita nesse arquivo; a chave
//! nem chega a existir. O `RunningAppID` parece estar amarrado ao subsistema
//! de Steam Input/controller, nao a toda sessao de jogo.
//!
//! Mecanismo atual: toda vez que a Steam lanca um jogo (nativo ou via Proton),
//! ela define a variavel de ambiente `SteamAppId`/`SteamGameId` no processo —
//! confirmado nos binarios do proprio Steam Runtime (`pressure-vessel`,
//! `steam-runtime-launch-options`). E o mesmo sinal que ferramentas como
//! MangoHud, gamescope e protontricks usam pra identificar "isso e um jogo
//! da Steam, appid X". Fazemos polling leve em `/proc/*/environ` (so nossos
//! proprios processos, sem custo de leitura de arquivos grandes) em vez de
//! inotify continuo nas pastas de save.

use playsync_core::{config::Config, hydra};
use std::collections::{HashSet, VecDeque};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::Duration;

const POLL_INTERVAL: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GameEvent {
    Started(u32),
    Stopped(u32),
}

pub struct ProcessWatcher {
    running: HashSet<u32>,
    pending: VecDeque<GameEvent>,
}

impl ProcessWatcher {
    pub fn new() -> Self {
        Self {
            running: HashSet::new(),
            pending: VecDeque::new(),
        }
    }

    /// Aguarda a proxima transicao de estado (inicio ou fim de um jogo).
    pub async fn next_event(&mut self) -> Option<GameEvent> {
        loop {
            if let Some(event) = self.pending.pop_front() {
                return Some(event);
            }

            tokio::time::sleep(POLL_INTERVAL).await;
            let current = tokio::task::spawn_blocking(scan_running_app_ids)
                .await
                .unwrap_or_default();

            for &id in current.difference(&self.running) {
                self.pending.push_back(GameEvent::Started(id));
            }
            for &id in self.running.difference(&current) {
                self.pending.push_back(GameEvent::Stopped(id));
            }
            self.running = current;
        }
    }
}

impl Default for ProcessWatcher {
    fn default() -> Self {
        Self::new()
    }
}

/// Varre `/proc/<pid>/environ` de todo mundo (falhas de permissao em processos
/// de outros usuarios sao ignoradas) procurando `SteamAppId=`/`SteamGameId=`.
fn scan_running_app_ids() -> HashSet<u32> {
    let mut ids = HashSet::new();
    let games = hydra::library(&Config::load_or_default().unwrap_or_default());

    let Ok(entries) = fs::read_dir("/proc") else {
        return ids;
    };

    let uid = fs::metadata("/proc/self").map(|m| m.uid()).ok();
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let environ = fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
        // cmdline pode ser publico, mesmo quando environ e privado.
        if !games.is_empty() && uid.is_some_and(|id| entry.metadata().is_ok_and(|m| m.uid() == id))
        {
            let exe = fs::read_link(entry.path().join("exe")).ok();
            let cmd = fs::read(entry.path().join("cmdline")).unwrap_or_default();
            if let Some(id) = hydra_process(&games, exe.as_deref(), &cmd, &environ) {
                ids.insert(id);
                continue;
            }
        }

        for var in environ.split(|&b| b == 0) {
            let var = String::from_utf8_lossy(var);
            let value = var
                .strip_prefix("SteamGameId=")
                .or_else(|| var.strip_prefix("SteamAppId="));
            if let Some(id) = value.and_then(|v| v.trim().parse::<u32>().ok()) {
                ids.insert(id);
            }
        }
    }

    ids
}

// Wine pode apresentar o executavel como Z:\pasta\jogo.exe. O prefixo
// permite identificar tambem processos filhos (ex.: Unreal Shipping).
fn hydra_process(games: &[hydra::Game], exe: Option<&Path>, cmd: &[u8], env: &[u8]) -> Option<u32> {
    let mut args = cmd
        .split(|b| *b == 0)
        .filter_map(|arg| std::str::from_utf8(arg).ok());
    if let Some(game) = games.iter().find(|g| Some(g.executable.as_path()) == exe) {
        return Some(game.id());
    }
    let first = args.next().unwrap_or_default();
    let program = match Path::new(first).file_name()?.to_str()? {
        "wine" | "wine64" | "wine-preloader" | "wine64-preloader" => {
            args.next().unwrap_or_default()
        }
        _ => first,
    };
    let program = program
        .strip_prefix("Z:")
        .or_else(|| program.strip_prefix("z:"))
        .unwrap_or(program)
        .replace('\\', "/");
    let path = Path::new(&program);
    if let Some(g) = games.iter().find(|g| g.executable == path) {
        return Some(g.id());
    }
    if !program.to_ascii_lowercase().ends_with(".exe")
        || program.to_ascii_lowercase().starts_with("c:/windows/")
    {
        return None;
    }
    let prefix = env
        .split(|b| *b == 0)
        .find_map(|v| std::str::from_utf8(v.strip_prefix(b"WINEPREFIX=")?).ok())?;
    let prefix = Path::new(prefix);
    let mut matches = games.iter().filter(|g| {
        [&g.runtime_prefix, &g.prefix].iter().any(|p| {
            prefix == p.as_path()
                || (prefix.ends_with("pfx") && prefix.parent() == Some(p.as_path()))
        })
    });
    let game = matches.next()?;
    matches.next().is_none().then(|| game.id())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_native_wine_and_child_but_not_helpers() {
        let games = [hydra::Game {
            steam_id: 42,
            executable: "/games/Example Game.exe".into(),
            prefix: "/isolated/pfx".into(),
            runtime_prefix: "/user/pfx".into(),
            title: "Example".into(),
        }];
        let id = Some(games[0].id());
        let check = |cmd: &[u8]| hydra_process(&games, None, cmd, b"WINEPREFIX=/user/pfx\0");
        assert_eq!(
            hydra_process(&games, Some(&games[0].executable), b"game", b""),
            id
        );
        assert_eq!(
            hydra_process(&games, None, b"wine64\0Z:\\games\\Example Game.exe\0", b""),
            id
        );
        assert_eq!(check(b"child.exe\0"), id);
        assert_eq!(check(b"C:\\windows\\system32\\services.exe\0"), None);
        assert_eq!(check(b"editor\0/games/Example Game.exe\0"), None);
        assert_eq!(
            hydra_process(&games, None, b"child.exe", b"WINEPREFIX=/other"),
            None
        );
    }
}

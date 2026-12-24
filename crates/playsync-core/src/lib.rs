//! Logica compartilhada entre `playsyncd` (daemon) e `playsync` (CLI/TUI):
//! deteccao da Steam e do Hydra, protocolo de IPC, historico em sqlite e backends de nuvem.

pub mod archive;
pub mod cloud;
pub mod config;
pub mod db;
pub mod hydra;
pub mod ipc;
pub mod manifest;
pub mod naming;
pub mod steam;
pub mod versions;

// Mantem o mesmo fluxo de backup e restore para os dois launchers.
pub fn discover_games() -> anyhow::Result<Vec<steam::GameSave>> {
    let config = config::Config::load_or_default().unwrap_or_default();
    let hydra = hydra::library(&config);
    let mut games = match steam::discover_steam_games() {
        Ok(games) => games,
        Err(err) if !hydra.is_empty() => {
            tracing::debug!(%err, "usando somente a biblioteca Hydra");
            Vec::new()
        }
        Err(err) => return Err(err),
    };
    games.extend(hydra.into_iter().map(hydra::Game::saves));
    for game in &mut games {
        if let Some(extra) = config.extra_save_paths.get(&game.app_id.to_string()) {
            for path in extra {
                if path.is_dir() && !game.save_paths.contains(path) {
                    game.save_paths.push(path.clone());
                }
            }
        }
    }
    Ok(games)
}

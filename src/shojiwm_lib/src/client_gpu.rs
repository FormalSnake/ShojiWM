//! Which GPU a client is offered as its main device, decided when it connects.
//!
//! Clients read the linux-dmabuf default feedback once and render on its main device for
//! good (Mesa's Vulkan device-select layer, NVIDIA's egl-wayland2, wgpu's adapter sort), so
//! the choice is made at bind time by which of two linux-dmabuf globals a client sees: games
//! get the one whose main device is the discrete GPU, everything else the client default.
//! A game is told apart by what launched it rather than by its name: Proton, Wine and Steam
//! leave their marks in the environment, and the launchers and wrappers in the ancestry.

use std::{
    fs,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, Ordering},
    },
};

use serde::Serialize;
use smithay::{
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    wayland::dmabuf::get_dmabuf,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ClientGpu {
    /// The client default device.
    #[default]
    Default,
    /// The discrete GPU, when it is not the client default.
    Game,
}

impl ClientGpu {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Game => "game",
        }
    }
}

/// Which linux-dmabuf global a client was shown, set by the globals' filters.
#[derive(Debug, Default)]
pub struct BoundGlobal(AtomicU8);

impl BoundGlobal {
    pub fn record(&self, gpu: ClientGpu) {
        self.0.store(gpu as u8 + 1, Ordering::Relaxed);
    }

    pub fn get(&self) -> Option<ClientGpu> {
        match self.0.load(Ordering::Relaxed) {
            1 => Some(ClientGpu::Default),
            2 => Some(ClientGpu::Game),
            _ => None,
        }
    }
}

/// Whether a client of class `gpu` sees the global serving `global`, while a game global
/// is up or not. Without one, every client sees the default global.
pub fn global_visible(global: ClientGpu, gpu: ClientGpu, game_global_up: bool) -> bool {
    match global {
        ClientGpu::Game => game_global_up && gpu == ClientGpu::Game,
        ClientGpu::Default => !game_global_up || gpu == ClientGpu::Default,
    }
}

/// One process of the client's ancestry, the client itself first.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProcessFacts {
    /// The basename of `/proc/<pid>/exe`, else `comm`.
    pub name: String,
    pub cmdline: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClientFacts {
    pub environ: Vec<(String, String)>,
    pub ancestry: Vec<ProcessFacts>,
}

/// The class and the fact that decided it, for the log and the debug state.
pub fn classify(facts: &ClientFacts) -> (ClientGpu, String) {
    let env = |key: &str| {
        facts
            .environ
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    };
    match env("SHOJI_GPU") {
        Some("discrete") => return (ClientGpu::Game, "SHOJI_GPU=discrete".into()),
        Some("integrated") => return (ClientGpu::Default, "SHOJI_GPU=integrated".into()),
        _ => {}
    }
    let set = |value: Option<&str>| value.is_some_and(|value| !value.is_empty() && value != "0");
    for key in ["SteamGameId", "SteamAppId", "UMU_ID", "WINEPREFIX", "STEAM_COMPAT_DATA_PATH"] {
        if set(env(key)) {
            return (ClientGpu::Game, format!("environment has {key}"));
        }
    }
    for process in &facts.ancestry {
        if let Some(reason) = game_process(process) {
            return (ClientGpu::Game, reason);
        }
    }
    (ClientGpu::Default, "no game marker".into())
}

fn game_process(process: &ProcessFacts) -> Option<String> {
    let basename = |path: &str| path.rsplit('/').next().unwrap_or(path).to_owned();
    let name = process.name.as_str();
    if name.starts_with("wine")
        || name.starts_with("pressure-vessel")
        || name.starts_with("gamescope")
        || name == "gamemoderun"
        || name == "proton"
    {
        return Some(format!("ancestry has {name}"));
    }
    if name == "reaper" && process.cmdline.iter().any(|arg| arg == "SteamLaunch") {
        return Some("ancestry has Steam's reaper".into());
    }
    // Scripts run by an interpreter: Proton is `python3 .../proton run`, gamemoderun a shell
    // script.
    process
        .cmdline
        .iter()
        .take(3)
        .map(|arg| basename(arg))
        .find(|arg| arg == "proton" || arg == "gamemoderun" || arg == "umu-run")
        .map(|arg| format!("ancestry runs {arg}"))
}

/// What `/proc` says of `pid` and its ancestors. `None` when it cannot be read (the client
/// exited, or lives in another pid namespace).
pub fn read_client_facts(pid: i32) -> Option<ClientFacts> {
    let environ = fs::read(format!("/proc/{pid}/environ"))
        .ok()?
        .split(|byte| *byte == 0)
        .filter_map(|entry| {
            let entry = String::from_utf8_lossy(entry);
            let (key, value) = entry.split_once('=')?;
            Some((key.to_owned(), value.to_owned()))
        })
        .collect();
    let mut ancestry = Vec::new();
    let mut current = pid;
    let own = std::process::id() as i32;
    while current > 1 && current != own && ancestry.len() < 32 {
        let Some(process) = read_process(current) else {
            break;
        };
        ancestry.push(process);
        let Some(parent) = parent_pid(current) else {
            break;
        };
        current = parent;
    }
    Some(ClientFacts { environ, ancestry })
}

fn read_process(pid: i32) -> Option<ProcessFacts> {
    let name = fs::read_link(format!("/proc/{pid}/exe"))
        .ok()
        .and_then(|exe| exe.file_name()?.to_str().map(str::to_owned))
        .or_else(|| {
            fs::read_to_string(format!("/proc/{pid}/comm"))
                .ok()
                .map(|comm| comm.trim().to_owned())
        })?;
    let cmdline = fs::read(format!("/proc/{pid}/cmdline"))
        .unwrap_or_default()
        .split(|byte| *byte == 0)
        .filter(|arg| !arg.is_empty())
        .map(|arg| String::from_utf8_lossy(arg).into_owned())
        .collect();
    Some(ProcessFacts { name, cmdline })
}

fn parent_pid(pid: i32) -> Option<i32> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name in parentheses may hold spaces and parentheses itself.
    let after_name = &stat[stat.rfind(')')? + 1..];
    after_name.split_whitespace().nth(1)?.parse().ok()
}

/// The GPU that allocated the buffer on `surface` now: `None` for shm or no buffer.
pub fn surface_buffer_gpu(surface: &WlSurface) -> Option<&'static str> {
    smithay::backend::renderer::utils::with_renderer_surface_state(surface, |state| {
        let dmabuf = get_dmabuf(state.buffer()?).ok()?;
        use smithay::backend::allocator::Buffer;
        let by_modifier = gpu_of_modifier(u64::from(dmabuf.format().modifier));
        Some(by_modifier.unwrap_or_else(|| {
            dmabuf
                .handles()
                .next()
                .and_then(|fd| {
                    use std::os::fd::AsRawFd;
                    fs::read_to_string(format!("/proc/self/fdinfo/{}", fd.as_raw_fd())).ok()
                })
                .and_then(|fdinfo| {
                    fdinfo
                        .lines()
                        .find_map(|line| line.strip_prefix("exp_name:"))
                        .map(|name| gpu_of_exporter(name.trim()))
                })
                .unwrap_or("unknown")
        }))
    })
    .flatten()
}

/// A window's client as [`ClientGpuInfo`] has it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowClientGpu {
    pub class: ClientGpu,
    pub reason: String,
}

/// What the compositor made of the client behind `surface`.
pub fn window_client_gpu(surface: &WlSurface) -> Option<WindowClientGpu> {
    use smithay::reexports::wayland_server::Resource;
    let client = surface.client()?;
    let gpu = client.get_data::<crate::state::ClientState>()?.gpu();
    Some(WindowClientGpu {
        class: gpu.class,
        reason: gpu.reason.clone(),
    })
}

/// A modifier's vendor byte. LINEAR and the implicit modifier name none.
fn gpu_of_modifier(modifier: u64) -> Option<&'static str> {
    match modifier >> 56 {
        0x01 => Some("intel"),
        0x02 => Some("amd"),
        0x03 => Some("nvidia"),
        _ => None,
    }
}

/// The driver a dma-buf's `exp_name` in fdinfo names.
fn gpu_of_exporter(exp_name: &str) -> &'static str {
    match exp_name {
        "i915" | "xe" => "intel",
        "amdgpu" | "radeon" => "amd",
        // NVIDIA's driver exports through the DRM PRIME helpers.
        "drm" | "nvidia-drm" | "nouveau" => "nvidia",
        _ => "unknown",
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GpuEntry {
    pub node: String,
    pub driver: String,
    /// `client-default`, `game` or `outputs only`.
    pub role: String,
    pub composites: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OutputGpuEntry {
    pub output: String,
    /// The node whose renderer draws its frames.
    pub compositing_node: String,
    pub scanout_node: String,
    /// `device:kind:formats` per tranche, the main tranche last.
    pub feedback_tranches: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientGpuEntry {
    pub pid: Option<i32>,
    pub command: Option<String>,
    pub class: ClientGpu,
    pub reason: String,
    /// The linux-dmabuf global it was shown, `None` before it looked.
    pub global: Option<ClientGpu>,
}

/// What the compositor knows of a client's GPU, held by its `ClientState`.
#[derive(Debug)]
pub struct ClientGpuInfo {
    pub pid: Option<i32>,
    pub command: Option<String>,
    pub class: ClientGpu,
    pub reason: String,
    pub global: BoundGlobal,
}

impl ClientGpuInfo {
    pub(crate) fn classify(pid: Option<i32>, command: Option<String>) -> Self {
        let (class, reason) = match pid.and_then(read_client_facts) {
            Some(facts) => classify(&facts),
            None => (ClientGpu::Default, "its /proc cannot be read".into()),
        };
        Self::new(pid, command, class, reason)
    }

    pub(crate) fn new(
        pid: Option<i32>,
        command: Option<String>,
        class: ClientGpu,
        reason: String,
    ) -> Self {
        Self {
            pid,
            command,
            class,
            reason,
            global: BoundGlobal::default(),
        }
    }

    fn entry(&self) -> ClientGpuEntry {
        ClientGpuEntry {
            pid: self.pid,
            command: self.command.clone(),
            class: self.class,
            reason: self.reason.clone(),
            global: self.global.get(),
        }
    }
}

/// What the GPUs do, for the log and an embedder ([`report`]).
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GpuReport {
    pub gpus: Vec<GpuEntry>,
    pub outputs: Vec<OutputGpuEntry>,
    pub clients: Vec<ClientGpuEntry>,
}

#[derive(Default)]
struct Published {
    gpus: Vec<GpuEntry>,
    outputs: Vec<OutputGpuEntry>,
    clients: Vec<(smithay::reexports::wayland_server::backend::ClientId, Arc<ClientGpuInfo>)>,
}

static PUBLISHED: Mutex<Option<Published>> = Mutex::new(None);

fn with_published<T>(f: impl FnOnce(&mut Published) -> T) -> T {
    f(PUBLISHED.lock().unwrap().get_or_insert_with(Published::default))
}

pub fn report() -> GpuReport {
    with_published(|published| GpuReport {
        gpus: published.gpus.clone(),
        outputs: published.outputs.clone(),
        clients: published.clients.iter().map(|(_, info)| info.entry()).collect(),
    })
}

pub(crate) fn publish_gpu(entry: GpuEntry) {
    with_published(|published| {
        published.gpus.retain(|gpu| gpu.node != entry.node);
        published.gpus.push(entry);
        published.gpus.sort_by(|a, b| a.node.cmp(&b.node));
    });
}

pub(crate) fn forget_gpu(node: &str) {
    with_published(|published| {
        published.gpus.retain(|gpu| gpu.node != node);
        published.outputs.retain(|output| output.scanout_node != node);
    });
}

pub(crate) fn publish_output(entry: OutputGpuEntry) {
    with_published(|published| {
        published.outputs.retain(|output| output.output != entry.output);
        published.outputs.push(entry);
        published.outputs.sort_by(|a, b| a.output.cmp(&b.output));
    });
}

pub(crate) fn forget_output(name: &str) {
    with_published(|published| published.outputs.retain(|output| output.output != name));
}

pub(crate) fn client_connected(
    id: smithay::reexports::wayland_server::backend::ClientId,
    info: Arc<ClientGpuInfo>,
) {
    with_published(|published| published.clients.push((id, info)));
}

pub(crate) fn client_disconnected(id: &smithay::reexports::wayland_server::backend::ClientId) {
    with_published(|published| published.clients.retain(|(client, _)| client != id));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn process(name: &str, cmdline: &[&str]) -> ProcessFacts {
        ProcessFacts {
            name: name.into(),
            cmdline: cmdline.iter().map(|arg| (*arg).into()).collect(),
        }
    }

    fn client(environ: &[(&str, &str)], ancestry: Vec<ProcessFacts>) -> ClientFacts {
        ClientFacts {
            environ: environ
                .iter()
                .map(|(key, value)| ((*key).into(), (*value).into()))
                .collect(),
            ancestry,
        }
    }

    fn session() -> Vec<ProcessFacts> {
        vec![
            process("formalwm", &["formalwm", "--tty"]),
            process("systemd", &["/usr/lib/systemd/systemd", "--user"]),
        ]
    }

    fn with_session(mut processes: Vec<ProcessFacts>) -> Vec<ProcessFacts> {
        processes.extend(session());
        processes
    }

    fn class(facts: &ClientFacts) -> ClientGpu {
        classify(facts).0
    }

    #[test]
    fn umu_run_with_proton_typed_in_a_terminal_is_a_game() {
        let facts = client(
            &[("UMU_ID", "umu-default"), ("WINEPREFIX", "/home/u/Games/umu/default")],
            with_session(vec![
                process("wine64-preloader", &["/home/u/.local/share/umu/proton/files/bin/wine64", "game.exe"]),
                process("python3", &["python3", "/home/u/.local/share/Steam/compatibilitytools.d/GE-Proton/proton", "waitforexitandrun", "game.exe"]),
                process("umu-run", &["umu-run", "game.exe"]),
                process("fish", &["fish"]),
                process("foot", &["foot"]),
            ]),
        );
        assert_eq!(class(&facts), ClientGpu::Game);
        let without_env = client(&[], facts.ancestry.clone());
        assert_eq!(class(&without_env), ClientGpu::Game);
    }

    #[test]
    fn a_steam_proton_game_is_a_game() {
        let facts = client(
            &[
                ("SteamGameId", "1091500"),
                ("STEAM_COMPAT_DATA_PATH", "/home/u/.local/share/Steam/steamapps/compatdata/1091500"),
            ],
            with_session(vec![
                process("Cyberpunk2077.exe", &["Z:\\Cyberpunk2077.exe"]),
                process("pressure-vessel-wrap", &["pressure-vessel-wrap"]),
                process("reaper", &["reaper", "SteamLaunch", "AppId=1091500", "--"]),
                process("steam", &["steam"]),
            ]),
        );
        assert_eq!(class(&facts), ClientGpu::Game);
    }

    #[test]
    fn a_native_steam_game_is_a_game() {
        let ancestry = with_session(vec![
            process("hl2_linux", &["./hl2_linux", "-game", "tf"]),
            process("reaper", &["reaper", "SteamLaunch", "AppId=440", "--"]),
            process("steam", &["steam"]),
        ]);
        assert_eq!(class(&client(&[("SteamAppId", "440")], ancestry.clone())), ClientGpu::Game);
        assert_eq!(class(&client(&[], ancestry)), ClientGpu::Game);
    }

    #[test]
    fn a_heroic_game_is_a_game() {
        let facts = client(
            &[("WINEPREFIX", "/home/u/Games/Heroic/Prefixes/default/Fortnite")],
            with_session(vec![
                process("FortniteClient.exe", &["C:\\FortniteClient.exe"]),
                process("wineserver", &["wineserver"]),
                process("heroic", &["/opt/Heroic/heroic"]),
            ]),
        );
        assert_eq!(class(&facts), ClientGpu::Game);
    }

    #[test]
    fn whatever_runs_in_gamescope_is_a_game() {
        let facts = client(
            &[],
            with_session(vec![
                process("gamescope-wl", &["gamescope", "-W", "2560", "--", "game"]),
            ]),
        );
        assert_eq!(class(&facts), ClientGpu::Game);
    }

    #[test]
    fn a_terminal_steams_own_window_and_zed_are_not_games() {
        let terminal = client(&[("TERM", "foot")], with_session(vec![process("foot", &["foot"])]));
        assert_eq!(class(&terminal), ClientGpu::Default);
        let steam = client(
            &[("SteamAppId", "0"), ("STEAM_RUNTIME", "1")],
            with_session(vec![
                process("steamwebhelper", &["./steamwebhelper", "-lang=en_US"]),
                process("steam", &["/home/u/.local/share/Steam/ubuntu12_32/steam"]),
            ]),
        );
        assert_eq!(class(&steam), ClientGpu::Default);
        let zed = client(
            &[("ZED_WINDOW_DECORATIONS", "server")],
            with_session(vec![process("zed-editor", &["/usr/lib/zed/zed-editor"])]),
        );
        assert_eq!(class(&zed), ClientGpu::Default);
    }

    #[test]
    fn shoji_gpu_wins_both_ways() {
        let game = client(
            &[("SteamGameId", "440"), ("SHOJI_GPU", "integrated")],
            with_session(vec![process("reaper", &["reaper", "SteamLaunch"])]),
        );
        assert_eq!(class(&game), ClientGpu::Default);
        let editor = client(
            &[("SHOJI_GPU", "discrete")],
            with_session(vec![process("blender", &["blender"])]),
        );
        assert_eq!(class(&editor), ClientGpu::Game);
    }

    #[test]
    fn an_unreadable_client_is_not_a_game() {
        assert_eq!(read_client_facts(i32::MAX), None);
        assert_eq!(class(&ClientFacts::default()), ClientGpu::Default);
    }

    #[test]
    fn games_alone_see_the_game_global_while_it_is_up() {
        use ClientGpu::*;
        assert!(global_visible(Default, Game, false));
        assert!(!global_visible(Game, Game, false));
        assert!(!global_visible(Default, Game, true));
        assert!(global_visible(Game, Game, true));
        assert!(global_visible(Default, Default, true));
        assert!(!global_visible(Game, Default, true));
    }

    #[test]
    fn a_buffer_names_its_gpu_by_modifier_else_by_exporter() {
        assert_eq!(gpu_of_modifier(0x0300_0000_0060_6015), Some("nvidia"));
        assert_eq!(gpu_of_modifier(0x0100_0000_0000_0009), Some("intel"));
        assert_eq!(gpu_of_modifier(0), None);
        assert_eq!(gpu_of_modifier(0x00ff_ffff_ffff_ffff), None);
        assert_eq!(gpu_of_exporter("i915"), "intel");
        assert_eq!(gpu_of_exporter("xe"), "intel");
        assert_eq!(gpu_of_exporter("drm"), "nvidia");
        assert_eq!(gpu_of_exporter("udmabuf"), "unknown");
    }

    #[test]
    fn this_process_is_read() {
        let facts = read_client_facts(std::process::id() as i32).unwrap();
        assert!(!facts.environ.is_empty());
    }
}

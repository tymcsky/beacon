//! Our own online status: online, idle after a while away, or what was
//! picked in settings, plus the game we're playing, detected from running
//! processes. Sent to friends with [`Node::set_status`].
//!
//! Game detection looks only at the names and folders of running programs,
//! on this device; nothing leaves it except the game's name, and only when
//! "Share the game I'm playing" is on. A program counts as a game when it is
//! on the list of well-known games below, or runs from a Steam, Epic or
//! Xbox game folder (then the folder names the game).

use std::{
    path::{Component, Path},
    sync::{Mutex, mpsc},
    time::Duration,
};

use beacon_core::{Availability, Game};
use beacon_net::Node;
use serde::Serialize;
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
use tauri::{AppHandle, Emitter, Manager};

use crate::activity::{Activity, StatusMode};

/// How often status and games are checked.
const CHECK_EVERY: Duration = Duration::from_secs(15);
/// No keyboard or mouse input for this long means idle.
const IDLE_AFTER_SECS: u64 = 10 * 60;

/// Our status as the UI shows it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct MeDto {
    /// What was picked: "online", "idle", "dnd" or "invisible".
    mode: StatusMode,
    /// What friends see: "online", "idle", "dnd", or "offline" when
    /// invisible.
    shown: &'static str,
    game: Option<String>,
    game_since_ms: u64,
    /// The game we detected, shared or not, so settings can say what it
    /// would show.
    detected: Option<String>,
}

/// Our status, managed by Tauri.
#[derive(Default)]
pub struct Presence(Mutex<MeDto>);

impl Presence {
    pub fn me(&self) -> MeDto {
        self.0.lock().unwrap().clone()
    }
}

pub fn availability_name(a: Availability) -> &'static str {
    match a {
        Availability::Online => "online",
        Availability::Idle => "idle",
        Availability::DoNotDisturb => "dnd",
        Availability::Offline => "offline",
    }
}

/// Starts the loop that keeps our status current.
pub fn spawn(app: AppHandle, node: Node) {
    let (tx, rx) = mpsc::channel();
    app.state::<Activity>().set_wake(tx);
    std::thread::Builder::new()
        .name("beacon-status".into())
        .spawn(move || run(app, node, rx))
        .expect("could not start the status thread");
}

fn run(app: AppHandle, node: Node, wake: mpsc::Receiver<()>) {
    // Phones don't let apps see what else is running.
    let mut sys = if cfg!(mobile) {
        None
    } else {
        System::new().ok()
    };
    let mut playing: Option<Game> = None;
    loop {
        let prefs = app.state::<Activity>().prefs();
        let found = sys.as_mut().and_then(|s| detect_game(s, playing.as_ref()));
        playing = match (playing, found) {
            (Some(old), Some(name)) if old.name == name => Some(old),
            (_, Some(name)) => Some(Game {
                name,
                since_ms: beacon_core::now_ms(),
            }),
            (_, None) => None,
        };
        let in_call = node.call().is_some();
        let away = idle_secs().is_some_and(|s| s >= IDLE_AFTER_SECS);
        let availability = match prefs.status {
            StatusMode::Invisible => None,
            StatusMode::Dnd => Some(Availability::DoNotDisturb),
            StatusMode::Idle => Some(Availability::Idle),
            // Playing with a controller, or talking in a call, is not away
            // even with no keyboard or mouse input.
            StatusMode::Online if away && playing.is_none() && !in_call => Some(Availability::Idle),
            StatusMode::Online => Some(Availability::Online),
        };
        let shared = playing.clone().filter(|_| prefs.share_game);
        tauri::async_runtime::block_on(node.set_status(availability, shared.clone()));
        let me = MeDto {
            mode: prefs.status,
            shown: availability.map_or("offline", availability_name),
            game: shared.as_ref().map(|g| g.name.clone()),
            game_since_ms: shared.as_ref().map_or(0, |g| g.since_ms),
            detected: playing.as_ref().map(|g| g.name.clone()),
        };
        let state = app.state::<Presence>();
        let changed = std::mem::replace(&mut *state.0.lock().unwrap(), me.clone()) != me;
        if changed {
            let _ = app.emit("presence:me", me);
        }
        match wake.recv_timeout(CHECK_EVERY) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// Seconds since the last keyboard or mouse input anywhere on the system,
/// where the OS says.
#[cfg(windows)]
fn idle_secs() -> Option<u64> {
    use windows_sys::Win32::{
        System::SystemInformation::GetTickCount,
        UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO},
    };
    let mut info = LASTINPUTINFO {
        cbSize: size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    // SAFETY: `info` is a valid LASTINPUTINFO with its size set.
    if unsafe { GetLastInputInfo(&mut info) } == 0 {
        return None;
    }
    // SAFETY: no arguments.
    let now = unsafe { GetTickCount() };
    Some(u64::from(now.wrapping_sub(info.dwTime)) / 1000)
}

#[cfg(target_os = "macos")]
fn idle_secs() -> Option<u64> {
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventSourceSecondsSinceLastEventType(state: i32, event_type: u32) -> f64;
    }
    const HID_SYSTEM_STATE: i32 = 1;
    const ANY_INPUT_EVENT: u32 = u32::MAX;
    // SAFETY: plain values in, a number out.
    let secs = unsafe { CGEventSourceSecondsSinceLastEventType(HID_SYSTEM_STATE, ANY_INPUT_EVENT) };
    (secs.is_finite() && secs >= 0.0).then_some(secs as u64)
}

/// Not available elsewhere: pick Idle by hand.
#[cfg(not(any(windows, target_os = "macos")))]
fn idle_secs() -> Option<u64> {
    None
}

/// The game running now, if any. Prefers the one already playing, so two
/// running games don't make the status flip.
fn detect_game(sys: &mut System, playing: Option<&Game>) -> Option<String> {
    sys.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing().with_exe(UpdateKind::OnlyIfNotSet),
    );
    let mut found = Vec::new();
    let mut java = Vec::new();
    for (pid, p) in sys.processes() {
        let name = p.name().to_string_lossy();
        match game_of(&name, p.exe()) {
            Some(g) => found.push(g),
            None if is_java(&name) => java.push(*pid),
            None => {}
        }
    }
    // Minecraft: Java Edition runs as plain Java; its command line says.
    if found.is_empty() && !java.is_empty() {
        sys.refresh_processes_specifics(
            ProcessesToUpdate::Some(&java),
            false,
            ProcessRefreshKind::nothing().with_cmd(UpdateKind::OnlyIfNotSet),
        );
        let minecraft = java.iter().filter_map(|pid| sys.process(*pid)).any(|p| {
            p.cmd()
                .iter()
                .any(|a| a.to_string_lossy().contains("net.minecraft"))
        });
        if minecraft {
            found.push("Minecraft".into());
        }
    }
    if let Some(g) = playing
        && found.contains(&g.name)
    {
        return Some(g.name.clone());
    }
    found.sort();
    found.into_iter().next()
}

fn is_java(name: &str) -> bool {
    matches!(stem(name).as_str(), "java" | "javaw")
}

/// A process's name in lowercase without ".exe".
fn stem(name: &str) -> String {
    let lower = name.to_lowercase();
    lower.strip_suffix(".exe").unwrap_or(&lower).to_string()
}

/// The game a process belongs to, from its name or folder.
fn game_of(name: &str, exe: Option<&Path>) -> Option<String> {
    let stem = stem(name);
    if let Some((_, game)) = KNOWN.iter().find(|(exe, _)| *exe == stem) {
        return Some((*game).to_string());
    }
    let exe = exe?;
    if NOT_GAMES.contains(&stem.as_str()) {
        return None;
    }
    let parts: Vec<String> = exe
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    let lower: Vec<String> = parts.iter().map(|p| p.to_lowercase()).collect();
    // The folder right after a library's root names the game; the program
    // must be inside it, not the folder itself.
    let after = |root: &[&str]| -> Option<&String> {
        let at = lower.windows(root.len()).position(|w| w == root)? + root.len();
        (at + 1 < parts.len()).then(|| &parts[at])
    };
    let folder = after(&["steamapps", "common"])
        .or_else(|| after(&["epic games"]))
        .or_else(|| after(&["xboxgames"]))?;
    let key = folder.to_lowercase();
    if NOT_GAME_FOLDERS.iter().any(|n| key.starts_with(n)) {
        return None;
    }
    Some(folder.clone())
}

/// Programs that live in game folders but aren't games.
const NOT_GAMES: &[&str] = &[
    "unitycrashhandler64",
    "unitycrashhandler32",
    "crashreportclient",
    "easyanticheat",
    "easyanticheat_eos",
    "easyanticheat_setup",
    "battleye",
    "beservice",
    "vc_redist.x64",
    "vc_redist.x86",
    "dxsetup",
];

/// Folders in game libraries that hold tools, not games.
const NOT_GAME_FOLDERS: &[&str] = &[
    "steamworks shared",
    "steamvr",
    "steam controller configs",
    "steam linux runtime",
    "proton",
    "wallpaper_engine",
    "wallpaper engine",
    "lossless scaling",
    "soundpad",
    "fpsvr",
    "ovr toolkit",
    "launcher",
    "directxredist",
    "epiconlineservices",
    "gaming services",
];

/// Well-known games by program name (lowercase, without ".exe"). Checked
/// before folders, since some games' folders have odd names.
const KNOWN: &[(&str, &str)] = &[
    ("league of legends", "League of Legends"),
    ("valorant-win64-shipping", "VALORANT"),
    ("cs2", "Counter-Strike 2"),
    ("dota2", "Dota 2"),
    ("fortniteclient-win64-shipping", "Fortnite"),
    ("r5apex", "Apex Legends"),
    ("r5apex_dx12", "Apex Legends"),
    ("overwatch", "Overwatch 2"),
    ("rocketleague", "Rocket League"),
    ("gta5", "Grand Theft Auto V"),
    ("gta5_enhanced", "Grand Theft Auto V"),
    ("eldenring", "ELDEN RING"),
    ("nightreign", "ELDEN RING NIGHTREIGN"),
    ("rainbowsix", "Rainbow Six Siege"),
    ("rainbowsix_vulkan", "Rainbow Six Siege"),
    ("tslgame", "PUBG: BATTLEGROUNDS"),
    ("destiny2", "Destiny 2"),
    ("robloxplayerbeta", "Roblox"),
    ("minecraft.windows", "Minecraft"),
    ("among us", "Among Us"),
    ("marvel-win64-shipping", "Marvel Rivals"),
    ("helldivers2", "HELLDIVERS 2"),
    ("palworld-win64-shipping", "Palworld"),
    ("valheim", "Valheim"),
    ("terraria", "Terraria"),
    ("lethal company", "Lethal Company"),
    ("rustclient", "Rust"),
    ("escapefromtarkov", "Escape from Tarkov"),
    ("hearthstone", "Hearthstone"),
    ("sc2_x64", "StarCraft II"),
    ("wow", "World of Warcraft"),
    ("diablo iv", "Diablo IV"),
    ("osu!", "osu!"),
    ("bg3", "Baldur's Gate 3"),
    ("bg3_dx11", "Baldur's Gate 3"),
    ("cyberpunk2077", "Cyberpunk 2077"),
    ("phasmophobia", "Phasmophobia"),
    ("deadbydaylight-win64-shipping", "Dead by Daylight"),
    ("fallguys_client_game", "Fall Guys"),
    ("warframe.x64", "Warframe"),
    ("pathofexile", "Path of Exile"),
    ("pathofexile_x64", "Path of Exile"),
    ("pathofexilesteam", "Path of Exile"),
    ("pathofexile_x64steam", "Path of Exile"),
    ("forzahorizon5", "Forza Horizon 5"),
    ("stardew valley", "Stardew Valley"),
    ("sotgame", "Sea of Thieves"),
    ("haloinfinite", "Halo Infinite"),
    ("fsd-win64-shipping", "Deep Rock Galactic"),
    ("huntgame", "Hunt: Showdown"),
    ("genshinimpact", "Genshin Impact"),
    ("starrail", "Honkai: Star Rail"),
    ("zenlesszonezero", "Zenless Zone Zero"),
    ("factorio", "Factorio"),
    ("rimworldwin64", "RimWorld"),
    ("civilizationvi", "Sid Meier's Civilization VI"),
    ("civilizationvi_dx12", "Sid Meier's Civilization VI"),
    ("civilizationvii", "Sid Meier's Civilization VII"),
    ("aoe2de_s", "Age of Empires II: Definitive Edition"),
    ("lostark", "Lost Ark"),
    ("ffxiv_dx11", "FINAL FANTASY XIV"),
    ("blackdesert64", "Black Desert"),
    ("rs2client", "RuneScape"),
    ("osclient", "Old School RuneScape"),
    ("gw2-64", "Guild Wars 2"),
    ("dontstarve_steam_x64", "Don't Starve Together"),
    ("brawlhalla", "Brawlhalla"),
    ("tf_win64", "Team Fortress 2"),
    ("gmod", "Garry's Mod"),
    ("left4dead2", "Left 4 Dead 2"),
    ("portal2", "Portal 2"),
    ("sonsoftheforest", "Sons Of The Forest"),
    ("enshrouded", "Enshrouded"),
    ("hogwartslegacy", "Hogwarts Legacy"),
    ("monsterhunterwilds", "Monster Hunter Wilds"),
    ("monsterhunterworld", "Monster Hunter: World"),
    ("factorygame-win64-shipping", "Satisfactory"),
    ("factorygamesteam-win64-shipping", "Satisfactory"),
    ("factorygameegs-win64-shipping", "Satisfactory"),
    ("cod", "Call of Duty"),
    ("bf2042", "Battlefield 2042"),
    ("project8", "Deadlock"),
    ("re4", "Resident Evil 4"),
    ("starfield", "Starfield"),
    ("witcher3", "The Witcher 3: Wild Hunt"),
    ("rdr2", "Red Dead Redemption 2"),
    ("teardown", "Teardown"),
    ("smite2-win64-shipping", "SMITE 2"),
    ("thefinals", "THE FINALS"),
];

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn win(path: &str) -> PathBuf {
        // Paths as Windows shows them, split the same way on any OS.
        PathBuf::from(path.replace('\\', "/"))
    }

    #[test]
    fn known_games_by_program_name() {
        assert_eq!(
            game_of("VALORANT-Win64-Shipping.exe", None).as_deref(),
            Some("VALORANT")
        );
        assert_eq!(
            game_of("cs2.exe", None).as_deref(),
            Some("Counter-Strike 2")
        );
        assert_eq!(
            game_of("League of Legends.exe", None).as_deref(),
            Some("League of Legends")
        );
        assert_eq!(game_of("explorer.exe", None), None);
    }

    #[test]
    fn games_by_library_folder() {
        let p = win("C:/Program Files (x86)/Steam/steamapps/common/Lethal Company Mod/Game.exe");
        assert_eq!(
            game_of("Game.exe", Some(&p)).as_deref(),
            Some("Lethal Company Mod")
        );
        let p = win("/home/sam/.local/share/Steam/steamapps/common/Hades II/Ship/Hades2");
        assert_eq!(game_of("Hades2", Some(&p)).as_deref(), Some("Hades II"));
        let p = win("D:/Epic Games/Kingdom Come Deliverance II/Bin/Win64/KCD2.exe");
        assert_eq!(
            game_of("KCD2.exe", Some(&p)).as_deref(),
            Some("Kingdom Come Deliverance II")
        );
        let p = win("C:/XboxGames/Grounded 2/Content/Grounded2.exe");
        assert_eq!(
            game_of("Grounded2.exe", Some(&p)).as_deref(),
            Some("Grounded 2")
        );
    }

    #[test]
    fn tools_in_game_folders_are_not_games() {
        let p = win("C:/Steam/steamapps/common/wallpaper_engine/wallpaper64.exe");
        assert_eq!(game_of("wallpaper64.exe", Some(&p)), None);
        let p = win("C:/Steam/steamapps/common/Lossless Scaling/LosslessScaling.exe");
        assert_eq!(game_of("LosslessScaling.exe", Some(&p)), None);
        let p = win(
            "C:/Program Files (x86)/Epic Games/Launcher/Portal/Binaries/Win64/EpicGamesLauncher.exe",
        );
        assert_eq!(game_of("EpicGamesLauncher.exe", Some(&p)), None);
        let p = win("C:/Steam/steamapps/common/Some Game/UnityCrashHandler64.exe");
        assert_eq!(game_of("UnityCrashHandler64.exe", Some(&p)), None);
        // The library folder itself, or a program right in it, isn't a game.
        let p = win("C:/Steam/steamapps/common/tool.exe");
        assert_eq!(game_of("tool.exe", Some(&p)), None);
        let p = win("C:/Program Files/Steam/steam.exe");
        assert_eq!(game_of("steam.exe", Some(&p)), None);
    }
}

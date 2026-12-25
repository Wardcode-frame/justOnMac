//! Sets up the Steam version of Just Cause 3 to run on this Mac.
//!
//! Bridgeplay does the actual work of running the game. It adds Wine to Mac
//! Steam, so the game starts from Steam's Play button.

pub mod launcher;

use std::ffi::{CString, c_char, c_int};
use std::fmt::Display;
use std::fs::File;
use std::io::{self, BufRead, Read, Write};
use std::iter::Peekable;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::str::Chars;
use std::time::Duration;
use std::{env, fs, thread};

use ct_codecs::{Base64, Decoder};
use ed25519_compact::{PublicKey, Signature};

/// Errors are messages to show the user.
pub type Result<T> = std::result::Result<T, String>;

// To change the Bridgeplay version, update both the URL and the checksum.
const BRIDGEPLAY_URL: &str =
    "https://github.com/raymondchins/Bridgeplay/releases/download/v0.7.74/Bridgeplay.zip";
const BRIDGEPLAY_SHA256: &str = "066a1966b709e1b9c91742a073e7ffbd752d2be72e1ae24fee88a4e5fc189988";
/// The version in that download. An older copy that setup installed is
/// updated, because 0.7.71 could get stuck before the game's first frame.
const BRIDGEPLAY_VERSION: &str = "0.7.74";

/// Matches only apps signed with the Bridgeplay developer's Apple certificate.
const BRIDGEPLAY_SIGNATURE: &str = "=identifier \"com.bridgeplay.Bridgeplay\" \
    and anchor apple generic \
    and certificate 1[field.1.2.840.113635.100.6.2.6] exists \
    and certificate leaf[field.1.2.840.113635.100.6.1.13] exists \
    and certificate leaf[subject.OU] = \"AF38EA29BA\"";

// Apple's graphics (the Game Porting Toolkit), packaged by Bridgeplay. This
// file changes with Bridgeplay's releases, so it has a signature instead of a
// fixed checksum.
const GRAPHICS_URL: &str = "https://github.com/raymondchins/Bridgeplay/releases/download/installer/Bridgeplay-Installer.zip";
const BRIDGEPLAY_PUBLIC_KEY: &str = "KrO6vVqAJozBSnfrLuyhBU/Kfhg8klI8ftl7CQ2sV98=";
const D3DMETAL: &str = "external/D3DMetal.framework";

/// Everything setup uses outside its own code, so tests can replace it.
pub struct Paths {
    /// Whether this Mac has Apple Silicon, instead of an Intel processor.
    pub apple_silicon: bool,
    /// This Mac's macOS version, such as "26.6.2".
    pub macos: String,
    /// Steam's data folder.
    pub steam_dir: PathBuf,
    pub steam_app: PathBuf,
    pub shortcut: PathBuf,
    /// Bridgeplay's data folder. Its location can't be changed.
    pub bridgeplay_data: PathBuf,
    /// Our program folder. Everything we download or save goes in here.
    pub program_dir: PathBuf,
    /// The macOS tools that open apps, check whether they're running, and
    /// check Steam's signature.
    pub open: PathBuf,
    pub pgrep: PathBuf,
    pub codesign: PathBuf,
    /// Exists if Apple's Rosetta is installed.
    pub rosetta: PathBuf,
    /// Shows messages in the app's window, instead of printing them.
    pub window: Option<fn(Message)>,
}

/// What setup tells the user as it runs.
pub enum Message<'a> {
    /// What it's doing now.
    Status(&'a str),
    /// How far along that is. Each one replaces the last.
    Progress(&'a str),
}

impl Paths {
    pub fn for_this_mac() -> Result<Self> {
        let home = env::home_dir().ok_or("Your home folder could not be found.")?;
        let support = home.join("Library/Application Support");
        let program_dir = env::current_exe()
            .and_then(fs::canonicalize)
            .ok()
            .and_then(|exe| program_dir_for(&exe, &home))
            .ok_or("The folder that justOnMac is in could not be found.")?;
        // This program can't just check which version of itself is running,
        // because Apple Silicon Macs can run the Intel version. Intel Macs
        // don't have this setting, so checking it fails.
        let apple_silicon = run(Command::new("/usr/sbin/sysctl").args(["-n", "hw.optional.arm64"]))
            .is_ok_and(|value| value.trim() == "1");
        let macos = run(Command::new("/usr/bin/sw_vers").arg("-productVersion"))?;
        Ok(Self {
            apple_silicon,
            macos: macos.trim().to_owned(),
            steam_dir: support.join("Steam"),
            steam_app: "/Applications/Steam.app".into(),
            shortcut: home.join("Applications/Just Cause 3.app"),
            bridgeplay_data: support.join("bridgeplay"),
            program_dir,
            open: "/usr/bin/open".into(),
            pgrep: "/usr/bin/pgrep".into(),
            codesign: "/usr/bin/codesign".into(),
            rosetta: "/Library/Apple/usr/libexec/oah/libRosettaRuntime".into(),
            window: None,
        })
    }

    pub fn bridgeplay_app(&self) -> PathBuf {
        self.program_dir.join("libs/Bridgeplay.app")
    }

    /// Where files are saved before we change them.
    pub fn backups(&self) -> PathBuf {
        self.program_dir.join("backups")
    }

    /// Messages can use more than one line. Spaces at the start of a line are
    /// only for Terminal.
    fn show(&self, message: &str) {
        match self.window {
            Some(show) => {
                let words: Vec<_> = message.split_whitespace().collect();
                show(Message::Status(&words.join(" ")));
            }
            None => println!("{message}"),
        }
    }
}

/// Chooses where this program saves files. In the project, that's the program
/// folder next to run/. Otherwise, it's a program folder next to this program
/// if it has already used one, so it can be moved. If not, it's in the user's
/// home folder. It can't always be next to this program, because macOS can run
/// a downloaded app from a temporary folder that can't be changed.
pub fn program_dir_for(exe: &Path, home: &Path) -> Option<PathBuf> {
    // If this is the app, use the folder that the whole app is in.
    let app = exe
        .ancestors()
        .find(|path| path.extension().is_some_and(|end| end == "app"));
    let folder = app.unwrap_or(exe).parent()?;
    if folder.ends_with("run") {
        let project = folder.with_file_name("program");
        if project.is_dir() {
            return Some(project);
        }
    }
    let next_to_this = folder.join("program");
    if next_to_this.join(".lock").exists() {
        return Some(next_to_this);
    }
    Some(home.join("justOnMac/program"))
}

/// Checks that Bridgeplay supports this Mac. If it doesn't, explains why and
/// lists other options. Only this check depends on the Mac, because justOnMac
/// itself also works on Intel Macs and older versions of macOS.
pub fn check_mac(paths: &Paths) -> Result<()> {
    if !paths.apple_silicon {
        return Err("\
This Mac has an Intel processor. Bridgeplay, which runs the game, needs Apple
Silicon, so updating macOS won't help. Nothing was changed.

Other options, which justOnMac can't set up:
- Boot Camp: installs Windows 10 on many Intel Macs, so the game can run
  directly in Windows. https://support.apple.com/102622
- GeForce NOW: plays your Steam copy on NVIDIA's servers.
  https://www.nvidia.com/geforce-now/
- CrossOver: a paid app with a free trial. We found no reports of this game
  working with it on Intel. https://www.codeweavers.com/crossover

More about these: https://github.com/JosiahHands/justOnMac#other-options"
            .into());
    }
    let version = paths.macos.split('.').next();
    let version: u32 = version
        .and_then(|version| version.parse().ok())
        .ok_or_else(|| format!("Could not understand the macOS version {:?}.", paths.macos))?;
    if version < 26 {
        return Err(format!(
            "\
This Mac has macOS {}. Bridgeplay, which runs the game, needs macOS 26 or
later. Nothing was changed.

Apple's list of Macs that can use macOS 26 goes back to the first Apple Silicon
Macs. Update macOS for free in Software Update, then run this again.
https://support.apple.com/122867

If you can't update, here are other options, which justOnMac can't set up:
- CrossOver: a paid app with a free trial. Players say this game works with it
  on macOS 26. We found no reports for older versions.
  https://www.codeweavers.com/crossover
- GeForce NOW: plays your Steam copy on NVIDIA's servers.
  https://www.nvidia.com/geforce-now/

More about these: https://github.com/JosiahHands/justOnMac#other-options",
            paths.macos
        ));
    }
    Ok(())
}

/// Sets up anything that's missing. Before downloading or changing anything,
/// gives `approve` a list of the changes.
pub fn install(paths: &Paths, approve: impl FnOnce(&str) -> Result<()>) -> Result<()> {
    // Do this first, so nothing is created on a Mac that isn't supported.
    check_mac(paths)?;

    // Keep this until setup finishes, so another copy of this program can't
    // act on old checks or open Steam while it's being changed.
    let _lock = lock(paths)?;

    paths.show("[1/3] Finding Just Cause 3...");
    let game = find_game(&paths.steam_dir);
    if let Ok(game) = &game {
        paths.show(&format!("      Found build {}", game.build_id));
        paths.show(&format!("      {}", game.install_dir.display()));
    }
    if !paths.steam_app.is_dir() {
        return Err(
            "Steam is not in the Applications folder. Install it or move it \
                    there, then run this again."
                .into(),
        );
    }

    // The first setup needs a finished game. After that, Steam handles game
    // updates. If a Steam update removes Bridgeplay, the game can look
    // unfinished until Bridgeplay is back, so that mustn't block a repair.
    let default_tool = chosen_tool(paths, "0");
    let has_windows_setting = without_windows_setting(paths)?.is_some();
    let set_up_before = default_tool
        .as_ref()
        .is_some_and(|tool| tool.starts_with(TOOL_PREFIX));
    if has_windows_setting || !set_up_before {
        game?;
    } else if game.is_err() {
        paths.show("      Steam will finish anything the game needs");
    }

    // Steam uses a game's own tool instead of the default, so setting up the
    // default wouldn't help.
    if let Some(tool) = chosen_tool(paths, GAME_ID)
        && tool != LAUNCHER_TOOL
        && Some(&tool) != default_tool.as_ref()
        && !tool_is_ready(paths, &tool)
    {
        return Err(format!(
            "Steam is set to run Just Cause 3 with \"{tool}\", which isn't ready to use. \
             Turn that off in the game's Properties in Steam, quit Steam, then run \
             this again."
        ));
    }

    let needs_bridgeplay =
        !bridgeplay_is_set_up(paths) || bridgeplay_is_outdated(paths) || update_is_pending(paths);
    let needs_launcher = !launcher_is_set_up(paths);
    if needs_bridgeplay || has_windows_setting || needs_launcher {
        approve(&changes(
            paths,
            needs_bridgeplay,
            has_windows_setting,
            needs_launcher,
        ))?;
        set_up(paths, needs_bridgeplay, has_windows_setting, needs_launcher)?;
    } else {
        paths.show("      Everything is already set up");
    }
    Ok(())
}

fn set_up(
    paths: &Paths,
    needs_bridgeplay: bool,
    has_windows_setting: bool,
    needs_launcher: bool,
) -> Result<()> {
    paths.show("[2/3] Getting everything ready...");
    if needs_bridgeplay {
        let app = paths.bridgeplay_app();
        if !app.exists() || bridgeplay_is_outdated(paths) {
            // Until Steam has the new version too, setup isn't finished, even
            // though the app looks up to date.
            let pending = update_marker(paths);
            write_file(&pending, BRIDGEPLAY_VERSION)
                .map_err(|error| failed("write", &pending, error))?;
            install_bridgeplay(paths)?;
        }
        check_signature(&app)?;
        install_graphics(paths)?;
        install_rosetta(paths)?;
    }

    paths.show("[3/3] Setting up Steam...");
    quit_steam(paths)?;
    if has_windows_setting {
        // Check again, because Steam may have started an update since step 1.
        let game = find_game(&paths.steam_dir)?;
        back_up_game(&game, paths)?;
        paths.show("      Backed up the game (uses almost no extra space)");
    }
    if needs_bridgeplay {
        set_up_bridgeplay(paths)?;
    }
    if has_windows_setting {
        // Without this setting or a working Bridgeplay, Steam could remove the
        // Windows version of the game. Steam must also be closed, because it
        // only reads the setting when it opens.
        if steam_is_running(paths)? {
            return Err("Steam was opened during setup. Quit it, then run this again.".into());
        }
        if !bridgeplay_is_set_up(paths) {
            return Err("Bridgeplay stopped working during setup. Run this again.".into());
        }
        stop_forcing_windows(paths)?;
        paths.show("      Removed the setting that makes Steam act like it's on Windows");
    }
    // Only if it was in the list the user approved.
    if needs_launcher {
        set_up_launcher(paths)?;
        paths.show("      Added the faster launcher");
    }
    if shortcut_opens_game(&paths.shortcut) {
        paths.show("      The shortcut in Applications starts the game too");
    }
    Ok(())
}

/// Lists what setup changes. In each item, every line after the first starts
/// with two spaces.
fn changes(
    paths: &Paths,
    needs_bridgeplay: bool,
    has_windows_setting: bool,
    needs_launcher: bool,
) -> String {
    let license = paths.program_dir.join("libs/gptk/License.rtf");
    let mut changes = "- Close Steam. Finish any other Steam downloads and games first.".to_owned();
    if needs_bridgeplay {
        changes += &format!(
            "
- Add Bridgeplay {BRIDGEPLAY_VERSION} to your Steam app, or update it, and re-sign
  Steam. This replaces Valve's signature and removes a macOS security
  protection. Valve doesn't support this, and it may break the Steam
  Subscriber Agreement.
- Download up to 610 MB, including Wine and Apple's Game Porting Toolkit.
  Apple's license allows developing, testing or evaluating games. It's
  unclear whether that covers playing them. Bridgeplay explains this here:
  https://github.com/raymondchins/Bridgeplay/blob/v0.7.74/docs/GPTK-LICENSE.md
  Apple's license will be saved here. Only continue if you accept it:
  {license}",
            license = license.display()
        );
        if !paths.rosetta.exists() {
            changes += "
- Install Apple's Rosetta. Only continue if you've read and accept its
  license, which is listed here: https://www.apple.com/legal/sla/";
        }
    }
    if has_windows_setting {
        changes += "
- Steam is set to act like it's on Windows. Back up the game and that
  setting, then remove the setting.";
    }
    if needs_launcher {
        changes += "
- Add a faster launcher to Steam, or update it, and set Steam to use it for
  this game. If you've chosen a tool for this game yourself, that isn't
  changed. To use less CPU, the launcher holds the frame rate to the
  display's refresh rate on every launch. It keeps display sync on, so the
  screen doesn't tear, and times frames to reach the screen sooner. A frame
  limit you've chosen yourself in Bridgeplay is kept. If you turn the limit
  off, the screen may tear a little. For smoother busy scenes without the
  limit, the launcher also turns off the game's own VSync once, after the game
  first saves its settings. You can turn it back on in the game's options.";
    }
    changes
}

/// Lists the changes in Terminal, and continues only if the user types "y".
pub fn ask_for_approval(changes: &str, is_terminal: bool, input: &mut impl BufRead) -> Result<()> {
    if !is_terminal {
        return Err("Setup needs your approval. Run justOnMac in Terminal.".into());
    }
    print!(
        "
Before you continue, setup will:

{changes}

The README explains how to undo this.

Type y and press Return to continue: "
    );
    let _ = io::stdout().flush();
    let mut answer = String::new();
    let _ = input.read_line(&mut answer);
    match answer.trim() {
        "y" | "Y" => Ok(()),
        _ => Err("You didn't approve the setup, so nothing was changed.".into()),
    }
}

/// What to tell the user when everything is ready. `power_settings` is what
/// `pmset -g` prints.
pub fn ready_message(power_settings: &str) -> String {
    let mut message =
        "To play, open Steam and press Play. The first start can take a few minutes.".to_owned();
    // The name depends on the Mac. For both, 1 is Low Power Mode.
    let low_power = power_settings.lines().any(|line| {
        let words: Vec<_> = line.split_whitespace().collect();
        matches!(words[..], ["lowpowermode" | "powermode", "1", ..])
    });
    if low_power {
        message += "\n\nLow Power Mode is on, which can slow the game down. For the best \
                    speed, plug in your Mac and turn it off in System Settings > Battery.";
    }
    message
}

/// Returns nothing if the settings can't be read, because they only affect
/// the advice in `ready_message`.
pub fn power_settings() -> String {
    run(Command::new("/usr/bin/pmset").arg("-g")).unwrap_or_default()
}

/// Starts the game the same way as Steam's Play button.
pub fn start_game(paths: &Paths) -> Result<()> {
    // Don't open Steam while another copy of this program is changing it.
    let _lock = lock(paths)?;
    // Naming the app makes sure this opens the Steam that Bridgeplay changed.
    run(Command::new(&paths.open)
        .arg("-a")
        .arg(&paths.steam_app)
        .arg(format!("steam://run/{GAME_ID}")))
    .map(|_| ())
    .map_err(|error| format!("Steam could not be opened. {error}"))
}

/// Keeps other copies of this program from making changes until it's dropped.
pub struct Lock(File);

impl Drop for Lock {
    fn drop(&mut self) {
        // Closing the file isn't always enough. Another program that's just
        // starting can briefly share it, which would keep it locked.
        let _ = self.0.unlock();
    }
}

/// Stops two copies of this program from making changes at the same time.
pub fn lock(paths: &Paths) -> Result<Lock> {
    let path = paths.program_dir.join(".lock");
    // A downloaded copy doesn't have a program folder until its first run.
    let file = fs::create_dir_all(&paths.program_dir)
        .and_then(|()| File::create(&path))
        .map_err(|error| failed("create", &path, error))?;
    file.try_lock()
        .map_err(|_| "justOnMac is already running. Let it finish first.")?;
    Ok(Lock(file))
}

// ---- Finding the game ----

/// Just Cause 3's app ID on Steam.
const GAME_ID: &str = "225540";

// Flags in the manifest's "StateFlags". Valve doesn't document these.
const FULLY_INSTALLED: u32 = 4;
const UPDATE_OPTIONAL: u32 = 16;
const APP_RUNNING: u32 = 64;

#[derive(Debug, PartialEq)]
pub struct Game {
    pub install_dir: PathBuf,
    /// Steam's build number, which identifies the installed version.
    pub build_id: String,
    /// Steam's record of this install.
    pub manifest: PathBuf,
}

/// Looks for a ready-to-play copy of the game in every Steam library.
/// If no copy is ready, reports the first problem found. Only reads files.
pub fn find_game(steam_dir: &Path) -> Result<Game> {
    if !steam_dir.is_dir() {
        return Err(
            "Steam's folder was not found. Install Steam and open it once, \
                    then run this again."
                .into(),
        );
    }

    let mut libraries = vec![steam_dir.to_path_buf()];
    let path = steam_dir.join("steamapps/libraryfolders.vdf");
    if let Some(file) = read_vdf(&path)? {
        let Some(Vdf::Block(folders)) = file.get("libraryfolders") else {
            return Err(bad_file(&path, "\"libraryfolders\" is missing"));
        };
        let folders = folders.iter().filter_map(|(_, folder)| folder.text("path"));
        libraries.extend(folders.map(PathBuf::from));
    }

    let mut problem = None;
    for library in libraries {
        match find_game_in(&library) {
            Ok(Some(game)) => return Ok(game),
            Ok(None) => {}
            Err(error) => {
                problem.get_or_insert(error);
            }
        }
    }
    Err(problem.unwrap_or_else(|| {
        "Just Cause 3 was not found in Steam. Install it in Steam, then run this again. \
         If it is on an external drive, connect the drive first."
            .into()
    }))
}

/// Returns `None` if Steam doesn't list the game in this library.
fn find_game_in(library: &Path) -> Result<Option<Game>> {
    let steamapps = library.join("steamapps");
    let path = steamapps.join(format!("appmanifest_{GAME_ID}.acf"));
    let Some(file) = read_vdf(&path)? else {
        return Ok(None);
    };
    let field = |key: &str| {
        file.get("AppState")
            .and_then(|manifest| manifest.text(key))
            .filter(|value| !value.is_empty())
            .ok_or_else(|| bad_file(&path, format!("{key:?} is missing")))
    };

    // Check Steam's status, not folder size or download progress. Steam
    // reserves the full disk space up front, and its saved progress can be out
    // of date. Any flag we don't know to be harmless means it isn't ready.
    let flags: u32 = field("StateFlags")?
        .parse()
        .map_err(|_| bad_file(&path, "\"StateFlags\" is not a valid number"))?;
    let harmless = FULLY_INSTALLED | UPDATE_OPTIONAL | APP_RUNNING;
    let build_id = field("buildid")?;
    if flags & FULLY_INSTALLED == 0 || flags & !harmless != 0 || build_id == "0" {
        return Err(
            "Just Cause 3 is not ready. Check Steam, let any download or update \
                    finish, then run this again."
                .into(),
        );
    }

    // These become part of file paths, so make sure they can't lead elsewhere.
    if !build_id.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(bad_file(&path, "\"buildid\" is not a valid number"));
    }
    let folder = Path::new(field("installdir")?);
    let parts: Vec<_> = folder.components().collect();
    if !matches!(parts[..], [Component::Normal(_)]) {
        return Err(bad_file(&path, "\"installdir\" is not a folder name"));
    }

    let install_dir = steamapps.join("common").join(folder);
    if !install_dir.join("JustCause3.exe").is_file() {
        return Err(format!(
            "Steam says Just Cause 3 is installed, but JustCause3.exe is missing from {}. \
             In Steam, use \"Verify integrity of game files\", then run this again.",
            install_dir.display()
        ));
    }
    Ok(Some(Game {
        install_dir,
        build_id: build_id.to_owned(),
        manifest: path.clone(),
    }))
}

/// Copies the game into our backups, in case Steam removes it. This uses an
/// APFS clone, which is instant and shares its disk space with the original.
/// It fails if the game is on another drive, rather than copying 60 GB.
pub fn back_up_game(game: &Game, paths: &Paths) -> Result<()> {
    let backup = paths.backups().join(format!("game-{}", game.build_id));
    if backup.exists() {
        return Ok(());
    }
    // Use a temporary name until it's finished, so a partial backup is never
    // mistaken for a complete one.
    let partial = paths.backups().join("game-partial");
    let _ = fs::remove_dir_all(&partial);
    let copy = |from: &Path| match from.file_name() {
        Some(name) => clone(from, &partial.join(name)),
        None => Err(io::ErrorKind::InvalidInput.into()),
    };
    let result = fs::create_dir_all(&partial)
        .and_then(|()| copy(&game.install_dir))
        .and_then(|()| copy(&game.manifest))
        .and_then(|()| fs::rename(&partial, &backup));
    if result.is_err() {
        let _ = fs::remove_dir_all(&partial);
    }
    result.map_err(|error| {
        let mut message = failed("back up", &game.install_dir, &error);
        if error.kind() == io::ErrorKind::CrossesDevices {
            message += ". The README explains what to do when the game is on another drive.";
        }
        message
    })
}

fn clone(from: &Path, to: &Path) -> io::Result<()> {
    unsafe extern "C" {
        fn clonefile(from: *const c_char, to: *const c_char, flags: u32) -> c_int;
    }
    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both strings end in NUL and live until the call returns.
    match unsafe { clonefile(from.as_ptr(), to.as_ptr(), 0) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

// ---- Bridgeplay ----

const TOOL_PREFIX: &str = "bridgeplay-proton-";

/// Checks that Steam loads Bridgeplay, that Steam's signature is valid, and
/// that the tool this game will use is ready.
pub fn bridgeplay_is_set_up(paths: &Paths) -> bool {
    let contents = paths.steam_app.join("Contents");
    let dylib = contents.join("MacOS/notproton.dylib");
    let loaded = run(Command::new("/usr/bin/plutil")
        .args(["-extract", "LSEnvironment.DYLD_INSERT_LIBRARIES", "raw"])
        .arg(contents.join("Info.plist")));
    // Bridgeplay signs Steam last. If that was interrupted, everything else
    // can look right, but Steam may not open.
    let signature = run(Command::new(&paths.codesign)
        .arg("--verify")
        .arg(&paths.steam_app));

    dylib.is_file()
        && loaded.is_ok_and(|loaded| Path::new(loaded.trim_end()) == dylib)
        && signature.is_ok()
        && chosen_tool(paths, GAME_ID)
            .filter(|tool| tool != LAUNCHER_TOOL)
            .or_else(|| chosen_tool(paths, "0"))
            .is_some_and(|tool| tool_is_ready(paths, &tool))
}

/// The tool Steam uses to run a game, if one is set. "0" is the default for
/// games without their own.
fn chosen_tool(paths: &Paths, game_id: &str) -> Option<String> {
    tool_setting(paths, game_id).filter(|name| !name.is_empty())
}

/// Like `chosen_tool`, but includes a setting that Steam has left empty.
fn tool_setting(paths: &Paths, game_id: &str) -> Option<String> {
    let config = read_vdf(&paths.steam_dir.join("config/config.vdf")).ok()??;
    let keys = [
        "InstallConfigStore",
        "Software",
        "Valve",
        "Steam",
        "CompatToolMapping",
        game_id,
    ];
    keys.iter()
        .try_fold(&config, |block, key| block.get(key))?
        .text("name")
        .map(str::to_owned)
}

/// Checks that the tool is in Steam, and that its copy of Wine can reach
/// Apple's graphics. These checks follow links, so they fail if the graphics
/// have moved.
fn tool_is_ready(paths: &Paths, tool: &str) -> bool {
    let Some(build) = tool.strip_prefix(TOOL_PREFIX) else {
        return false;
    };
    let steam_tool = paths.steam_dir.join("compatibilitytools.d").join(tool);
    let wine = paths
        .bridgeplay_data
        .join(format!("runners/crossover-{build}/CrossOver/lib"));
    steam_tool.join("run").is_file()
        && wine.join("notproton-backends/d3dmetal.enabled").is_file()
        && wine.join("external/D3DMetal.framework").is_dir()
        && wine.join("external/libd3dshared.dylib").is_file()
        && wine.join("wine/x86_64-windows/d3d11.dll").is_file()
}

// ---- The faster launcher ----

/// Steam only finds a game's Windows saves, which Steam Cloud needs, if the
/// tool's name contains "proton". Don't start it with "bridgeplay", because
/// Bridgeplay manages those.
pub const LAUNCHER_TOOL: &str = "justonmac-proton";

const LAUNCHER_MANIFEST: &str = r#""manifest"
{
  "version" "2"
  "commandline" "/run %verb%"
}
"#;

/// The default Bridgeplay tool, which the launcher stands in for.
pub fn bridgeplay_tool(paths: &Paths) -> Option<String> {
    chosen_tool(paths, "0").filter(|tool| tool_is_ready(paths, tool))
}

/// The launcher is a copy of this program, so it needs replacing after an
/// update. This compares their versions because the app and the Terminal
/// version are signed differently. If the user chose another tool for this
/// game, the launcher isn't needed.
pub fn launcher_is_set_up(paths: &Paths) -> bool {
    match tool_setting(paths, GAME_ID) {
        Some(tool) if tool == LAUNCHER_TOOL => {}
        Some(_) => return true,
        None => return false,
    }
    let folder = paths
        .steam_dir
        .join("compatibilitytools.d")
        .join(LAUNCHER_TOOL);
    let same = |name: &str, text: &str| {
        fs::read_to_string(folder.join(name)).is_ok_and(|saved| saved == text)
    };
    same("toolmanifest.vdf", LAUNCHER_MANIFEST)
        && same("compatibilitytool.vdf", &launcher_description())
        && same("version", env!("CARGO_PKG_VERSION"))
        && folder.join("run").is_file()
}

fn launcher_description() -> String {
    format!(
        r#""compatibilitytools"
{{
  "compat_tools"
  {{
    "{LAUNCHER_TOOL}"
    {{
      "install_path" "."
      "display_name" "justOnMac (Bridgeplay, faster start)"
      "from_oslist" "windows"
      "to_oslist" "macos"
    }}
  }}
}}
"#
    )
}

/// Adds the launcher to Steam, then sets Steam to use it for this game. Steam
/// must be closed, because it replaces its settings when it closes.
pub fn set_up_launcher(paths: &Paths) -> Result<()> {
    if steam_is_running(paths)? {
        return Err("Steam was opened during setup. Quit it, then run this again.".into());
    }
    let tools = paths.steam_dir.join("compatibilitytools.d");
    let folder = tools.join(LAUNCHER_TOOL);
    // Write a new file instead of copying this one, so it doesn't keep the
    // download's details. Use another name first, in case this is interrupted.
    let install = || {
        let program = fs::read(env::current_exe()?)?;
        fs::create_dir_all(&folder)?;
        let partial = folder.join("run.partial");
        fs::write(&partial, program)?;
        fs::set_permissions(&partial, fs::Permissions::from_mode(0o755))?;
        fs::rename(&partial, folder.join("run"))?;
        write_file(&folder.join("version"), env!("CARGO_PKG_VERSION"))?;
        write_file(&folder.join("toolmanifest.vdf"), LAUNCHER_MANIFEST)?;
        write_file(
            &folder.join("compatibilitytool.vdf"),
            &launcher_description(),
        )
    };
    install().map_err(|error: io::Error| failed("add the launcher to", &folder, error))?;
    if tool_setting(paths, GAME_ID).is_some() {
        return Ok(());
    }

    // This file can include sign-in details, so never copy it anywhere else.
    let path = paths.steam_dir.join("config/config.vdf");
    let config = read_file(&path)?.ok_or_else(|| bad_file(&path, "it is missing"))?;
    let changed = with_launcher(&config).map_err(|reason| bad_file(&path, reason))?;
    let mode = fs::metadata(&path).map(|file| file.permissions());
    let partial = path.with_extension("partial");
    let save = || {
        fs::write(&partial, "")?;
        fs::set_permissions(&partial, mode?)?;
        fs::write(&partial, &changed)?;
        // Check again just before replacing it, because copying the launcher
        // takes a moment. If Steam changed its settings, keep them.
        if steam_is_running(paths).unwrap_or(true)
            || read_file(&path).ok().flatten() != Some(config)
        {
            return Err(io::Error::other(
                "Steam was opened during setup. Quit it, then run this again.",
            ));
        }
        fs::rename(&partial, &path)
    };
    save().map_err(|error| {
        let _ = fs::remove_file(&partial);
        failed("change", &path, error)
    })
}

/// Adds only the launcher to Steam's settings, and leaves the rest exactly
/// the same. Checks the result before returning it.
pub fn with_launcher(config: &str) -> Result<String> {
    let keys = ["InstallConfigStore", "Software", "Valve", "Steam"];
    let tools = |text: &str| -> Result<Vec<(String, Vdf)>> {
        let mut block = parse_vdf(text)?;
        for key in keys.iter().chain(&["CompatToolMapping"]) {
            let Vdf::Block(entries) = block else {
                return Err(format!("{key:?} is not in a block"));
            };
            let found = entries
                .into_iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(key));
            block = found.ok_or_else(|| format!("{key:?} is missing"))?.1;
        }
        match block {
            Vdf::Block(entries) => Ok(entries),
            Vdf::Text(_) => Err("\"CompatToolMapping\" is not a block".into()),
        }
    };
    let before = tools(config)?;
    if before.iter().any(|(id, _)| id == GAME_ID) {
        return Err("it already has a tool for this game".into());
    }
    let key = "\"CompatToolMapping\"";
    if config.matches(key).count() != 1 {
        return Err("\"CompatToolMapping\" isn't there exactly once".into());
    }
    let start = config.find(key).unwrap_or_default();
    let open = config[start..]
        .find('{')
        .ok_or("\"CompatToolMapping\" is not a block")?;
    let at = start + open + 1;
    let tabs = "\t".repeat(5);
    let entry = format!(
        "\n{tabs}\"{GAME_ID}\"\n{tabs}{{\n{tabs}\t\"name\"\t\t\"{LAUNCHER_TOOL}\"\n\
         {tabs}\t\"config\"\t\t\"\"\n{tabs}\t\"priority\"\t\t\"250\"\n{tabs}}}"
    );
    let changed = format!("{}{entry}{}", &config[..at], &config[at..]);
    let after = tools(&changed)?;
    let is_right = after
        .first()
        .is_some_and(|(id, tool)| id == GAME_ID && tool.text("name") == Some(LAUNCHER_TOOL));
    if !is_right || after[1..] != before[..] {
        return Err("the launcher couldn't be added safely".into());
    }
    Ok(changed)
}

/// Whether the Bridgeplay app that setup installed is older than the version
/// it downloads. A copy the user installed somewhere else isn't changed.
pub fn bridgeplay_is_outdated(paths: &Paths) -> bool {
    let plist = paths.bridgeplay_app().join("Contents/Info.plist");
    let numbers = |version: &str| -> Vec<u32> {
        version
            .trim()
            .split('.')
            .map(|part| part.parse().unwrap_or(0))
            .collect()
    };
    plist.is_file()
        && run(Command::new("/usr/bin/plutil")
            .args(["-extract", "CFBundleShortVersionString", "raw"])
            .arg(&plist))
        .is_ok_and(|version| numbers(&version) < numbers(BRIDGEPLAY_VERSION))
}

/// Exists from replacing Bridgeplay until Steam has been updated too.
fn update_marker(paths: &Paths) -> PathBuf {
    paths.program_dir.join("bridgeplay-update-pending")
}

fn update_is_pending(paths: &Paths) -> bool {
    update_marker(paths).exists()
}

/// Downloads Bridgeplay, checks it, then moves it into our libs folder.
pub fn install_bridgeplay(paths: &Paths) -> Result<()> {
    paths.show("      Downloading Bridgeplay (31 MB)...");
    install_download(&paths.bridgeplay_app(), |work| {
        let zip = work.join("Bridgeplay.zip");
        download(paths, BRIDGEPLAY_URL, &zip)?;
        let checksum = run(Command::new("/usr/bin/shasum")
            .args(["-a", "256"])
            .arg(&zip))?;
        if checksum.split_whitespace().next() != Some(BRIDGEPLAY_SHA256) {
            return Err(
                "The Bridgeplay download is damaged or has been changed, so it \
                        was not installed. Run this again to retry."
                    .into(),
            );
        }
        unzip(&zip, work)?;
        let app = work.join("Bridgeplay.app");
        check_signature(&app)?;
        Ok(app)
    })
}

/// Downloads Apple's graphics into our libs folder, then adds a link to them
/// where Bridgeplay looks. If there's already a real folder there, Bridgeplay
/// or the user added it, so leaves it for Bridgeplay to check.
pub fn install_graphics(paths: &Paths) -> Result<()> {
    let link = paths.bridgeplay_data.join("gptk");
    if !link.is_symlink() && link.exists() {
        return Ok(());
    }

    let graphics = paths.program_dir.join("libs/gptk");
    if !graphics.exists() {
        paths.show("      Downloading Apple's graphics (47 MB)...");
        install_download(&graphics, |work| download_graphics(paths, work))?;
    }
    check_graphics(&graphics)?;

    // Replace any old link, because the project may have moved.
    if link.is_symlink() {
        fs::remove_file(&link).map_err(|error| failed("replace", &link, error))?;
    }
    fs::create_dir_all(&paths.bridgeplay_data)
        .and_then(|()| symlink(&graphics, &link))
        .map_err(|error| failed("create", &link, error))
}

fn download_graphics(paths: &Paths, work: &Path) -> Result<PathBuf> {
    let zip = work.join("graphics.zip");
    let signature = work.join("graphics.zip.sig");
    for attempt in 1.. {
        download(paths, &format!("{GRAPHICS_URL}.sig"), &signature)?;
        download(paths, GRAPHICS_URL, &zip)?;
        let data = fs::read(&zip).map_err(|error| failed("read", &zip, error))?;
        let text = read_file(&signature)?.unwrap_or_default();
        match check_download(&data, &text) {
            Ok(()) => break,
            Err(error) if attempt == 3 => return Err(error),
            // Bridgeplay replaces these two files a few seconds apart, so they
            // may not match. Download both again.
            Err(_) => {
                paths.show("      The download didn't pass its check. Trying again...");
                let _ = fs::remove_file(&zip);
                let _ = fs::remove_file(&signature);
                thread::sleep(Duration::from_secs(10));
            }
        }
    }
    unzip(&zip, work)?;
    let graphics = work.join("Bridgeplay/gptk");
    check_graphics(&graphics)?;
    Ok(graphics)
}

/// Checks Bridgeplay's signature. This covers the whole download, including
/// Windows files that macOS can't check. `signature` is the text of its .sig
/// file: a base64 signature, then the download's size.
pub fn check_download(data: &[u8], signature: &str) -> Result<()> {
    let check = || {
        let mut parts = signature.split_whitespace();
        let (signature, size) = (parts.next()?, parts.next()?);
        if parts.next().is_some() || size.parse() != Ok(data.len()) {
            return None;
        }
        let key = Base64::decode_to_vec(BRIDGEPLAY_PUBLIC_KEY, None).ok()?;
        let key = PublicKey::from_slice(&key).ok()?;
        let signature = Base64::decode_to_vec(signature, None).ok()?;
        let signature = Signature::from_slice(&signature).ok()?;
        key.verify(data, &signature).ok()
    };
    check().ok_or_else(|| {
        "The download of Apple's graphics is damaged or has been changed, so it was \
         not installed. Run this again to retry."
            .into()
    })
}

/// Checks that Apple's license is included and Apple's Mac files are unmodified.
fn check_graphics(graphics: &Path) -> Result<()> {
    let signed_by_apple = |file: &str| {
        run(Command::new("/usr/bin/codesign")
            .args(["--verify", "--deep", "--strict", "-R=anchor apple"])
            .arg(graphics.join(file)))
        .is_ok()
    };
    if graphics.join("License.rtf").is_file()
        && signed_by_apple(D3DMETAL)
        && signed_by_apple("external/libd3dshared.dylib")
    {
        return Ok(());
    }
    Err(format!(
        "Apple's graphics in {} did not pass their security check, so they were not \
         used. Delete that folder, then run this again.",
        graphics.display()
    ))
}

/// Gives `get` a temporary folder next to `target`, then moves what it returns
/// to `target`. A move is all or nothing, so it can't leave half an install.
fn install_download(target: &Path, get: impl FnOnce(&Path) -> Result<PathBuf>) -> Result<()> {
    // An older copy waits here until the new one is in place. If setup was
    // interrupted while swapping them, put the older one back first.
    let old = target.with_extension("old");
    if old.exists() && !target.exists() {
        fs::rename(&old, target).map_err(|error| failed("restore", target, error))?;
    }
    let work = target.with_file_name("download");
    let _ = fs::remove_dir_all(&work);
    fs::create_dir_all(&work).map_err(|error| failed("create", &work, error))?;
    let result = get(&work).and_then(|downloaded| {
        let had_old = target.exists();
        if had_old {
            let _ = fs::remove_dir_all(&old);
            fs::rename(target, &old).map_err(|error| failed("replace", target, error))?;
        }
        match fs::rename(&downloaded, target) {
            Ok(()) => {
                let _ = fs::remove_dir_all(&old);
                Ok(())
            }
            Err(error) => {
                if had_old {
                    let _ = fs::rename(&old, target);
                }
                Err(failed("install", target, error))
            }
        }
    });
    let _ = fs::remove_dir_all(&work);
    result
}

fn unzip(zip: &Path, folder: &Path) -> Result<()> {
    let mut ditto = Command::new("/usr/bin/ditto");
    run(ditto.args(["-x", "-k"]).arg(zip).arg(folder)).map(|_| ())
}

fn download(paths: &Paths, url: &str, file: &Path) -> Result<()> {
    for attempt in 1..=5 {
        if attempt > 1 {
            paths.show("      The download was interrupted. Trying again...");
            thread::sleep(Duration::from_secs(2));
        }
        // "--continue-at -" resumes from what the last attempt downloaded.
        let status = Command::new("/usr/bin/curl")
            .args(["--disable", "--fail", "--location", "--progress-bar"])
            .args(["--proto", "=https", "--proto-redir", "=https", "--http1.1"])
            .args(["--connect-timeout", "20"])
            .args(["--speed-limit", "1024", "--speed-time", "60"])
            .args(["--continue-at", "-", "--output"])
            .arg(file)
            .arg(url)
            .status()
            .map_err(|error| format!("Could not start the download: {error}"))?;
        if status.success() {
            return Ok(());
        }
        // 22, 33 and 36 can mean the server won't resume, so start again.
        if matches!(status.code(), Some(22 | 33 | 36)) {
            let _ = fs::remove_file(file);
        }
    }
    Err(
        "The download could not be finished. Check your internet connection, \
         then run this again."
            .into(),
    )
}

/// Checks that the app is unmodified, comes from Bridgeplay's developer and is
/// allowed by macOS. macOS won't do this itself, because files downloaded with
/// curl aren't marked as coming from the internet.
pub fn check_signature(app: &Path) -> Result<()> {
    run(Command::new("/usr/bin/codesign")
        .args(["--verify", "--deep", "--strict", "-R", BRIDGEPLAY_SIGNATURE])
        .arg(app))
    .and_then(|_| {
        run(Command::new("/usr/sbin/spctl")
            .args(["--assess", "--type", "execute"])
            .arg(app))
    })
    .map(|_| ())
    .map_err(|error| {
        format!(
            "{} did not pass its security check, so it was not opened. \
             Delete it, then run this again. {error}",
            app.display()
        )
    })
}

/// The user accepts Rosetta's license when they approve the setup.
fn install_rosetta(paths: &Paths) -> Result<()> {
    if paths.rosetta.exists() {
        return Ok(());
    }
    paths.show("      Installing Apple's Rosetta...");
    run(Command::new("/usr/sbin/softwareupdate").args(["--install-rosetta", "--agree-to-license"]))
        .map(|_| ())
        .map_err(|error| {
            format!("Rosetta could not be installed. Run this again to retry. {error}")
        })
}

/// Adds Bridgeplay to Steam, then installs Wine and makes it the default way to
/// run Windows games. Steam must be closed.
pub fn set_up_bridgeplay(paths: &Paths) -> Result<()> {
    paths.show("      Adding Bridgeplay to Steam...");
    // With "--unattended", Bridgeplay stops if Steam has been opened again,
    // instead of closing it.
    let install = ["--install-into-steam", "--unattended"];
    // Wait up to about ten minutes for permission.
    for attempt in 1.. {
        match run_bridgeplay(paths, &install, "installed into Steam.") {
            Ok(_) => break,
            Err(error) if !error.contains("App Management") => return Err(error),
            Err(_) if attempt == 200 => {
                return Err("Bridgeplay still doesn't have permission to change Steam. \
                            Run this again when you're ready."
                    .into());
            }
            Err(_) => {}
        }
        if attempt == 1 {
            paths.show(
                "      macOS needs your permission. In the settings window, turn on
      Bridgeplay under App Management. If it's already on, turn it
      off and on again. Setup will then continue by itself.",
            );
            run(Command::new(&paths.open).arg(
                "x-apple.systempreferences:com.apple.settings.PrivacySecurity.extension\
                 ?Privacy_AppBundles",
            ))?;
        }
        thread::sleep(Duration::from_secs(3));
    }

    paths.show("      Installing Wine (about 530 MB)...");
    let output = run_bridgeplay(paths, &["--setup-winecx"], "WineCX is set up.")?;
    if !output.contains("Game Porting Toolkit linked") {
        return Err(format!(
            "Bridgeplay couldn't use Apple's graphics. Delete {}, then run this again.",
            paths.bridgeplay_data.join("gptk").display()
        ));
    }
    if !bridgeplay_is_set_up(paths) {
        return Err("Bridgeplay finished, but something is still missing. \
                    Run this again to retry."
            .into());
    }
    let _ = fs::remove_file(update_marker(paths));
    Ok(())
}

/// Runs one of Bridgeplay's setup commands and returns what it prints.
/// `finished` is what it prints when it succeeds.
fn run_bridgeplay(paths: &Paths, command: &[&str], finished: &str) -> Result<String> {
    let logs = paths.program_dir.join("logs");
    let (output, errors) = (logs.join("output.txt"), logs.join("errors.txt"));
    fs::create_dir_all(&logs)
        .and_then(|()| fs::write(&output, ""))
        .and_then(|()| fs::write(&errors, ""))
        .map_err(|error| failed("write to", &logs, error))?;
    // Bridgeplay may be partway through writing a character, so don't require
    // valid text.
    let read = |path| String::from_utf8_lossy(&fs::read(path).unwrap_or_default()).into_owned();

    // Using "open" means macOS asks for permission for Bridgeplay, not for
    // Terminal. "open" doesn't report whether the command worked, so check
    // what it printed instead.
    let mut open = Command::new(&paths.open)
        .args(["-W", "-n", "-g", "--stdout"])
        .arg(&output)
        .arg("--stderr")
        .arg(&errors)
        .arg(paths.bridgeplay_app())
        .arg("--args")
        .args(command)
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("Could not open Bridgeplay: {error}"))?;
    let mut shown = String::new();
    loop {
        let closed = open
            .try_wait()
            .map_err(|error| format!("Could not wait for Bridgeplay: {error}"))?
            .is_some();
        let text = read(&output);
        // Keep updating one line, because downloads print a lot of progress.
        let latest = text.lines().last().unwrap_or_default();
        if latest != shown {
            match paths.window {
                Some(show) => show(Message::Progress(latest)),
                None => {
                    print!("\r\x1b[2K      {latest}");
                    let _ = io::stdout().flush();
                }
            }
            shown = latest.to_owned();
        }
        if closed {
            if !shown.is_empty() && paths.window.is_none() {
                println!();
            }
            if text.lines().any(|line| line.ends_with(finished)) {
                return Ok(text);
            }
            // If Bridgeplay didn't open at all, only "open" knows why.
            let mut open_error = String::new();
            if let Some(mut stderr) = open.stderr.take() {
                let _ = stderr.read_to_string(&mut open_error);
            }
            let error = read(&errors) + &open_error;
            return Err(format!("Bridgeplay could not finish. {}", error.trim()));
        }
        thread::sleep(Duration::from_millis(500));
    }
}

// ---- Steam's settings and the shortcut ----

/// Closes Steam and waits for it to finish. Steam saves its settings as it
/// closes, which would undo changes made while it's open.
pub fn quit_steam(paths: &Paths) -> Result<()> {
    if !steam_is_running(paths)? {
        return Ok(());
    }
    paths.show("      Closing Steam...");
    run(Command::new(&paths.open).args(["-g", "steam://exit"]))?;
    for _ in 0..60 {
        thread::sleep(Duration::from_secs(1));
        if !steam_is_running(paths)? {
            return Ok(());
        }
    }
    Err("Steam did not close. Choose Steam > Quit Steam, then run this again.".into())
}

/// Checks only this account's Steam. We can't close anyone else's.
fn steam_is_running(paths: &Paths) -> Result<bool> {
    let user = fs::metadata(&paths.steam_dir)
        .map_err(|error| failed("check", &paths.steam_dir, error))?
        .uid();
    let status = Command::new(&paths.pgrep)
        .args(["-x", "-U", &user.to_string(), "steam_osx"])
        .stdout(Stdio::null())
        .status();
    match status.map(|status| status.code()) {
        Ok(Some(0)) => Ok(true),
        Ok(Some(1)) => Ok(false),
        _ => Err("Could not check whether Steam is open.".into()),
    }
}

fn steam_dev_cfg(paths: &Paths) -> PathBuf {
    let client = "Steam.AppBundle/Steam/Contents/MacOS";
    paths.steam_dir.join(client).join("steam_dev.cfg")
}

/// Returns steam_dev.cfg's original text, and its text without the line that
/// makes Steam act like it's on Windows. Returns `None` if that line isn't there.
fn without_windows_setting(paths: &Paths) -> Result<Option<(String, String)>> {
    let Some(original) = read_file(&steam_dev_cfg(paths))? else {
        return Ok(None);
    };
    let kept: String = original
        .split_inclusive('\n')
        .filter(|line| {
            let words: Vec<_> = line.split_whitespace().collect();
            words != ["@sSteamCmdForcePlatformType", "windows"]
        })
        .collect();
    Ok((kept != original).then_some((original, kept)))
}

/// Removes that line, because Bridgeplay expects Steam to know it's on a Mac.
/// Saves the original first.
pub fn stop_forcing_windows(paths: &Paths) -> Result<()> {
    let Some((original, kept)) = without_windows_setting(paths)? else {
        return Ok(());
    };
    let path = steam_dev_cfg(paths);
    let backup = paths.backups().join("steam_dev.cfg");
    if !backup.exists() {
        fs::create_dir_all(paths.backups())
            .and_then(|()| write_file(&backup, &original))
            .map_err(|error| failed("save", &backup, error))?;
    }
    if kept.trim().is_empty() {
        fs::remove_file(&path)
    } else {
        write_file(&path, &kept)
    }
    .map_err(|error| failed("change", &path, error))
}

/// Steam's shortcut asks Steam to start the game, just like the Play button,
/// so it doesn't need replacing.
pub fn shortcut_opens_game(shortcut: &Path) -> bool {
    let link = format!("steam://run/{GAME_ID}");
    fs::read_to_string(shortcut.join("Contents/MacOS/run.sh"))
        .is_ok_and(|script| script.split_whitespace().any(|word| word == link))
}

// ---- Steam's file format ----

/// VDF, the text format Steam uses for its files. This supports only what
/// Steam writes: quoted keys, each with a quoted value or a `{ ... }` block.
#[derive(Debug, PartialEq)]
pub enum Vdf {
    Text(String),
    Block(Vec<(String, Vdf)>),
}

impl Vdf {
    /// Ignores case, because Steam is not consistent about it.
    pub fn get(&self, key: &str) -> Option<&Vdf> {
        let Vdf::Block(entries) = self else {
            return None;
        };
        let entry = entries
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key));
        entry.map(|(_, value)| value)
    }

    pub fn text(&self, key: &str) -> Option<&str> {
        match self.get(key)? {
            Vdf::Text(text) => Some(text),
            Vdf::Block(_) => None,
        }
    }
}

pub fn parse_vdf(input: &str) -> Result<Vdf> {
    parse_block(&mut input.chars().peekable(), false)
}

fn parse_block(chars: &mut Peekable<Chars>, nested: bool) -> Result<Vdf> {
    let mut entries = Vec::new();
    loop {
        let key = match next_char(chars) {
            Some('"') => parse_text(chars)?,
            Some('}') if nested => return Ok(Vdf::Block(entries)),
            None if !nested => return Ok(Vdf::Block(entries)),
            None => return Err("the file ends too early".into()),
            Some(other) => return Err(format!("unexpected character {other:?}")),
        };
        let value = match next_char(chars) {
            Some('"') => Vdf::Text(parse_text(chars)?),
            Some('{') => parse_block(chars, true)?,
            _ => return Err(format!("{key:?} has no value")),
        };
        entries.push((key, value));
    }
}

/// Reads the rest of a quoted string, after its opening quote.
fn parse_text(chars: &mut Peekable<Chars>) -> Result<String> {
    let mut text = String::new();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Ok(text),
            '\\' => match chars.next() {
                Some('n') => text.push('\n'),
                Some('t') => text.push('\t'),
                Some(escaped @ ('"' | '\\')) => text.push(escaped),
                Some(other) => text.extend(['\\', other]),
                None => break,
            },
            _ => text.push(c),
        }
    }
    Err("a quoted value is not closed".into())
}

fn next_char(chars: &mut Peekable<Chars>) -> Option<char> {
    while chars.next_if(|c| c.is_whitespace()).is_some() {}
    chars.next()
}

// ---- Helpers ----

/// Returns `None` if the file doesn't exist.
fn read_vdf(path: &Path) -> Result<Option<Vdf>> {
    read_file(path)?
        .map(|text| parse_vdf(&text).map_err(|reason| bad_file(path, reason)))
        .transpose()
}

/// Returns `None` if the file doesn't exist.
fn read_file(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(failed("read", path, error)),
    }
}

/// Writes a new file, then swaps it into place, so being interrupted can't
/// leave `path` half-written.
fn write_file(path: &Path, text: &str) -> io::Result<()> {
    let partial = path.with_extension("partial");
    fs::write(&partial, text)?;
    fs::rename(&partial, path)
}

/// Runs a command and returns what it prints, or its error message.
fn run(command: &mut Command) -> Result<String> {
    let output = command
        .output()
        .map_err(|error| format!("Could not run {:?}: {error}", command.get_program()))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    }
}

fn failed(action: &str, path: &Path, error: impl Display) -> String {
    format!("Could not {action} {}: {error}", path.display())
}

fn bad_file(path: &Path, reason: impl Display) -> String {
    format!("Could not understand {}: {reason}", path.display())
}

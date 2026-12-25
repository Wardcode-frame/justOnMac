//! Starts the game for Steam, faster than Bridgeplay's own script does.
//!
//! Before every start, Steam checks whether the game needs anything installed.
//! Bridgeplay then sets up Wine twice, once for that check and once for the
//! game, even if nothing has changed. After Bridgeplay has started the game
//! successfully, this skips a check that already passed, and runs the same
//! final command that Bridgeplay used. If anything that could change that
//! command is different, Bridgeplay does all of its usual steps instead.
//!
//! Steam runs this as a compatibility tool: `run <verb> <program> ...`

use std::collections::BTreeMap;
use std::ffi::{CString, OsStr, OsString, c_char, c_int, c_void};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::macos::fs::MetadataExt as _;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{FileExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{env, fs, io, thread};

use crate::{GAME_ID, LAUNCHER_TOOL, Paths, Result, bridgeplay_tool, failed, run, write_file};

/// The part of Bridgeplay's script that starts the game. A copy of the script
/// also saves this command. If this ever changes, nothing is saved, so every
/// launch uses Bridgeplay's usual steps.
const START: &str = "  env -i HOME=\"$HOME\" USER=\"$USER\" LOGNAME=\"$LOGNAME\" SHELL=\"$SHELL\" \
     TMPDIR=\"$TMPDIR\" \\\n    __CF_USER_TEXT_ENCODING=\"$__CF_USER_TEXT_ENCODING\" \"$@\" \
     >> \"$log\" 2>&1 5>&- &";

/// Leaves out variables such as SteamUser and SteamAppId. They can be private
/// or change each time, so they always come from Steam.
const SAVE: &str = r#"  (umask 077; for item in HOME="$HOME" USER="$USER" LOGNAME="$LOGNAME" \
    SHELL="$SHELL" TMPDIR="$TMPDIR" __CF_USER_TEXT_ENCODING="$__CF_USER_TEXT_ENCODING" "$@"; do
    case "$item" in Steam*=*) ;; *) printf '%s\0' "$item" ;; esac
  done > "$JUSTONMAC_RECORD") || true
"#;

/// The frame pacer, code/pacer.m, which build.rs builds.
const PACER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/pacer.dylib"));

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn stop_requested(_: c_int) {
    STOP.store(true, Ordering::Relaxed);
}

unsafe extern "C" {
    fn signal(signal: c_int, handler: extern "C" fn(c_int)) -> usize;
    fn kill(pid: c_int, signal: c_int) -> c_int;
    fn sysctl(
        name: *const c_int,
        length: u32,
        old: *mut u8,
        old_length: *mut usize,
        new: *const u8,
        new_length: usize,
    ) -> c_int;
    fn getuid() -> u32;
    fn fcntl(file: c_int, command: c_int, ...) -> c_int;
    fn getattrlist(
        path: *const c_char,
        wanted: *const AttributeList,
        found: *mut c_void,
        length: usize,
        options: u32,
    ) -> c_int;
}

/// macOS's `struct attrlist`.
#[repr(C)]
struct AttributeList {
    count: u16,
    reserved: u16,
    common: u32,
    volume: u32,
    folder: u32,
    file: u32,
    fork: u32,
}

/// macOS's `struct flock`.
#[repr(C)]
struct FileLock {
    start: i64,
    length: i64,
    pid: c_int,
    kind: i16,
    whence: i16,
}

const SIGHUP: c_int = 1;
const SIGINT: c_int = 2;
const SIGKILL: c_int = 9;
const SIGTERM: c_int = 15;

/// How many seconds Bridgeplay's Wine stays open after its last program.
const WINE_STAYS_OPEN: u64 = 30;
/// How many seconds the program that `start_wine_early` runs stays open.
const EARLY_PROGRAM: u64 = 10;

/// The parts of Wine that Bridgeplay checks before every launch. Without one
/// of them, Wine didn't finish setting up its files.
const CORE_DLLS: [&str; 7] = [
    "kernel32", "mspatcha", "ucrtbase", "user32", "version", "win32u", "ws2_32",
];

/// Microsoft's C++ runtime. Bridgeplay tells Wine to use each one that isn't
/// Wine's own.
const CPP_RUNTIMES: [&str; 11] = [
    "concrt140",
    "msvcp140",
    "msvcp140_1",
    "msvcp140_2",
    "msvcp140_atomic_wait",
    "msvcp140_codecvt_ids",
    "vcamp140",
    "vccorlib140",
    "vcomp140",
    "vcruntime140",
    "vcruntime140_1",
];

/// Returns this tool's folder if Steam is running this program as the tool.
pub fn tool_folder(exe: &Path) -> Option<PathBuf> {
    let folder = exe.parent()?;
    (exe.ends_with("run") && folder.ends_with(LAUNCHER_TOOL)).then(|| folder.to_path_buf())
}

/// Does what Steam asked, and returns the exit code to give it.
pub fn main(tool: &Path) -> Result<i32> {
    let paths = Paths::for_this_mac()?;
    let bridgeplay = bridgeplay_tool(&paths).ok_or("Bridgeplay's tool was not found.")?;
    let launch = Launch {
        tool: tool.to_path_buf(),
        bridgeplay: paths
            .steam_dir
            .join("compatibilitytools.d")
            .join(bridgeplay),
        bridgeplay_data: paths.bridgeplay_data,
        wine_servers: format!("/tmp/.wine-{}", user_id()).into(),
        args: env::args_os().skip(1).collect(),
        env: env::vars_os().collect(),
    };
    launch.with_frame_pacer().run()
}

pub struct Launch {
    pub tool: PathBuf,
    /// The Bridgeplay tool that this one stands in for.
    pub bridgeplay: PathBuf,
    pub bridgeplay_data: PathBuf,
    /// Where Wine keeps a folder for each of this user's running servers.
    pub wine_servers: PathBuf,
    /// The verb, then the program to run.
    pub args: Vec<OsString>,
    pub env: BTreeMap<OsString, OsString>,
}

/// A Bridgeplay setting, and whether a value is one Bridgeplay's per-game
/// files accept for it.
type Setting = (&'static str, fn(&str) -> bool);

/// The settings that choose a frame limit, or turn it off.
const FRAME_LIMITS: [Setting; 2] = [("FPS_LIMIT", is_frame_limit), ("FPS_LIMIT_OFF", is_switch)];

/// The other settings that affect how this limits frames.
const FRAME_GENERATION: Setting = ("FRAMEGEN", is_frame_generation_setting);
const SUSTAINED: Setting = ("SUSTAINED", is_switch);

/// The longest line this keeps from a settings file. Bridgeplay rejects values
/// over 1024 characters, so a longer line can't hold a setting it accepts.
const LONGEST_LINE: usize = 4096;

/// What Bridgeplay's settings files choose, from reading each of them once.
#[derive(Default)]
struct FileSettings {
    /// The value Bridgeplay's per-game files give each setting.
    fixes: BTreeMap<&'static str, String>,
    /// Whether a pick in Bridgeplay's in-game sidebar sets a frame limit.
    sidebar_limit: bool,
}

/// The final command Bridgeplay used to start the game.
#[derive(Debug, PartialEq)]
pub struct Recorded {
    pub env: Vec<(OsString, OsString)>,
    pub command: Vec<OsString>,
}

/// Whether Wine is running for the game's Wine files.
enum Wine {
    Closed,
    Open(WineServer),
    /// It's starting or closing, or its details can't be read.
    Unknown,
}

struct WineServer {
    pid: c_int,
    /// The socket's disk, place on it and creation time, as Bridgeplay writes
    /// them. Each new server makes its own socket.
    socket: String,
}

impl Launch {
    /// Left alone, the game draws frames faster than the display can show them,
    /// and each extra frame costs as much CPU as one that's shown. On High, the
    /// game drew about 220 FPS on a 120 Hz display. Holding it to the display's
    /// refresh rate cut its CPU use in the opening by about 40%.
    ///
    /// Bridgeplay's own frame limit can do that too. justOnMac's frame pacer
    /// waits for each frame's slot before the game asks for its next drawable.
    /// It keeps display sync on while it paces, so it works whatever the user
    /// chose for Bridgeplay's VSync.
    ///
    /// This keeps any frame limit the user chose for Bridgeplay, including
    /// turning the limit off. Bridgeplay's limit is used instead of the pacer
    /// with frame generation or sustained performance, or if the pacer can't
    /// be saved.
    pub fn with_frame_pacer(mut self) -> Self {
        let starts_game = self
            .args
            .first()
            .is_some_and(|verb| verb == "waitforexitandrun");
        if !self.is_this_game() || !starts_game {
            return self;
        }
        let files = self.file_settings();
        if self.user_chose_limit(&files) {
            return self;
        }
        // Frame generation makes its own frames between the game's.
        let frame_generation = self
            .chosen_value(FRAME_GENERATION, &files)
            .is_some_and(|value| !is_off(OsStr::new(&value)));
        // Sustained performance lowers Bridgeplay's limit while the Mac runs
        // hot, even if no limit is set. Only exactly 1 turns it on.
        let sustained = self
            .chosen_value(SUSTAINED, &files)
            .is_some_and(|value| value == "1");
        let pacer = (!frame_generation && !sustained)
            .then(|| self.save_pacer())
            .flatten();
        let Some(pacer) = pacer else {
            return self.with_display_limit();
        };
        // Bridgeplay loads these after its own overlay, in the game's process.
        let name = OsString::from("STEAM_DYLD_INSERT_LIBRARIES");
        let mut libraries = self.env.remove(&name).unwrap_or_default();
        if !libraries.is_empty() {
            libraries.push(":");
        }
        libraries.push(pacer);
        self.env.insert(name, libraries);
        self
    }

    /// Bridgeplay's frame limit, held to the display's refresh rate. This
    /// keeps any frame limit the user chose for Bridgeplay, including turning
    /// it off.
    pub fn with_frame_limit(self) -> Self {
        if self.is_this_game() && !self.user_chose_limit(&self.file_settings()) {
            return self.with_display_limit();
        }
        self
    }

    fn with_display_limit(mut self) -> Self {
        self.env
            .insert("BRIDGEPLAY_FPS_LIMIT".into(), "display".into());
        self
    }

    /// Saves the frame pacer next to this program, if it isn't there already.
    /// A new file replaces the old one, so a game that's using it is fine.
    fn save_pacer(&self) -> Option<PathBuf> {
        let path = self.tool.join("pacer.dylib");
        if fs::read(&path).is_ok_and(|saved| saved == PACER) {
            return Some(path);
        }
        let partial = self
            .tool
            .join(format!("pacer.dylib.{}", std::process::id()));
        let saved = fs::write(&partial, PACER).and_then(|()| fs::rename(&partial, &path));
        if saved.is_err() {
            let _ = fs::remove_file(&partial);
            return None;
        }
        Some(path)
    }

    fn is_this_game(&self) -> bool {
        self.var("STEAM_COMPAT_APP_ID") == Some(OsStr::new(GAME_ID))
    }

    /// Whether the user chose a frame limit, or turned it off, in Steam's
    /// launch options, with the BRIDGEPLAY_ or NOTPROTON_ prefix, or in
    /// Bridgeplay's settings files in a way that Bridgeplay accepts.
    fn user_chose_limit(&self, files: &FileSettings) -> bool {
        files.sidebar_limit
            || FRAME_LIMITS.iter().any(|&(setting, _)| {
                files.fixes.contains_key(setting) || self.launch_option(setting).is_some()
            })
    }

    /// The value Bridgeplay uses for `setting`: a launch option, then its
    /// per-game files.
    fn chosen_value(&self, (setting, _): Setting, files: &FileSettings) -> Option<String> {
        self.launch_option(setting)
            .map(|value| value.to_string_lossy().into_owned())
            .or_else(|| files.fixes.get(setting).cloned())
    }

    /// The launch option for `setting`, NOTPROTON_ before BRIDGEPLAY_. As in
    /// Bridgeplay, one that's set but empty still wins over the ones after it.
    fn launch_option(&self, setting: &str) -> Option<&OsString> {
        ["NOTPROTON_", "BRIDGEPLAY_"]
            .iter()
            .find_map(|prefix| self.env.get(OsStr::new(&format!("{prefix}{setting}"))))
    }

    /// Bridgeplay's per-game files, in the order it reads them.
    fn fix_files(&self) -> [PathBuf; 4] {
        [
            ("gamefixes-default", "default"),
            ("gamefixes", "default"),
            ("gamefixes-default", GAME_ID),
            ("gamefixes", GAME_ID),
        ]
        .map(|(folder, name)| {
            self.bridgeplay_data
                .join(folder)
                .join(format!("{name}.conf"))
        })
    }

    /// Where Bridgeplay's in-game sidebar saves a pick, until Steam moves it to
    /// the launch options.
    fn sidebar_file(&self) -> PathBuf {
        self.bridgeplay_data
            .join(format!("quick-settings/{GAME_ID}.conf"))
    }

    /// Reads each of Bridgeplay's settings files once.
    fn file_settings(&self) -> FileSettings {
        let mut settings = FileSettings::default();
        // The last value Bridgeplay accepts wins. It ignores files over 64 KiB.
        for path in self.fix_files() {
            read_settings(&path, 65536, |line| {
                let Some((key, value)) = fix_setting(line) else {
                    return;
                };
                for (setting, valid) in FRAME_LIMITS
                    .into_iter()
                    .chain([FRAME_GENERATION, SUSTAINED])
                {
                    if key == setting && valid(value) {
                        settings.fixes.insert(setting, value.to_string());
                    }
                }
            });
        }
        // Bridgeplay applies this at the next start. It only takes the
        // BRIDGEPLAY_ names here, and ignores links and files over 4 KiB.
        let sidebar = self.sidebar_file();
        if !sidebar.is_symlink() {
            read_settings(&sidebar, 4096, |line| {
                let pick = line
                    .strip_prefix("BRIDGEPLAY_")
                    .and_then(|line| line.split_once('='));
                settings.sidebar_limit |= pick.is_some_and(|(key, value)| {
                    FRAME_LIMITS
                        .iter()
                        .any(|(setting, valid)| key == *setting && valid(value))
                });
            });
        }
        settings
    }

    /// Turns off the game's own VSync once. With it on, any frame that misses
    /// the display's refresh waits for the next one, so busy scenes drop
    /// towards half the refresh rate. This happens the first time the game has
    /// saved its settings. If the user turns it back on in the game's options,
    /// it stays on.
    pub fn turn_off_game_vsync(&self) {
        let done = self.tool.join("game-vsync-off");
        let settings = self.data().join(
            "pfx/drive_c/users/steamuser/Documents/Square Enix/Just Cause 3/Saves/0/settings.json",
        );
        if done.exists() {
            return;
        }
        // The game hasn't saved its settings yet, so try again next time.
        let Ok(mut text) = fs::read_to_string(&settings) else {
            return;
        };
        let Some(at) = vsync_value(&text) else {
            return;
        };
        if text.as_bytes()[at] == b'1' {
            text.replace_range(at..at + 1, "0");
            let Ok(file) = fs::metadata(&settings) else {
                return;
            };
            let partial =
                settings.with_file_name(format!(".settings.json.justonmac-{}", std::process::id()));
            let saved = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&partial)
                .and_then(|mut new| new.write_all(text.as_bytes()))
                .and_then(|()| fs::set_permissions(&partial, file.permissions()))
                .and_then(|()| fs::rename(&partial, &settings));
            if saved.is_err() {
                let _ = fs::remove_file(&partial);
                return;
            }
        }
        let _ = write_file(&done, "");
    }

    pub fn run(&self) -> Result<i32> {
        let verb = self.args.first().map(|verb| verb.as_bytes());
        self.wait_for_wine_to_close();
        let is_game = self.var("STEAM_COMPAT_APP_ID") == Some(OsStr::new(GAME_ID))
            && self.var("STEAM_COMPAT_DATA_PATH").is_some();
        match verb {
            Some(b"run") if is_game && self.is_install_check() => self.check_installs(),
            Some(b"waitforexitandrun") if is_game => self.start(),
            _ => {
                // This replaces this program, so it only returns if it fails.
                let error = self.bridgeplay_command(&self.bridgeplay).exec();
                Err(failed("run", &self.bridgeplay, error))
            }
        }
    }

    fn var(&self, name: &str) -> Option<&OsStr> {
        self.env
            .get(OsStr::new(name))
            .map(OsString::as_os_str)
            .filter(|value| !value.is_empty())
    }

    fn data(&self) -> PathBuf {
        self.var("STEAM_COMPAT_DATA_PATH")
            .unwrap_or_default()
            .into()
    }

    fn is_install_check(&self) -> bool {
        self.args
            .get(1)
            .is_some_and(|program| Path::new(program).ends_with("iscriptevaluator.exe"))
    }

    fn bridgeplay_command(&self, folder: &Path) -> Command {
        let mut command = Command::new(folder.join("run"));
        command.args(&self.args).env_clear().envs(&self.env);
        command
    }

    /// Skips the install check if it has already passed and nothing it
    /// depends on has changed since.
    fn check_installs(&self) -> Result<i32> {
        let saved = self.tool.join("install-check");
        let key = self.install_key();
        // The check can install these itself, so they're added after it.
        let with_runtimes = |key: &String| format!("{key}\n{}", self.cpp_runtimes());
        if key.is_some() && fs::read_to_string(&saved).ok() == key.as_ref().map(with_runtimes) {
            self.log("skipped install check");
            self.start_wine_early();
            return Ok(0);
        }
        let _ = fs::remove_file(&saved);
        let folder = self.check_folder();
        let status = self
            .bridgeplay_command(&folder)
            .status()
            .map_err(|error| failed("run", &folder, error))?;
        if let Some(key) = key
            && status.success()
        {
            let _ = write_file(&saved, &with_runtimes(&key));
        }
        Ok(exit_code(status))
    }

    /// The tool to run the install check with. Bridgeplay skips steps that its
    /// last run already did, but only if that run used the same script. The
    /// game uses the copy, so the check does too. Bridgeplay also shares a
    /// template for new Wine files between games, and makes it again if the
    /// script is different, so its own script sets those up.
    fn check_folder(&self) -> PathBuf {
        (!self.bridgeplay_has_work())
            .then(|| self.copy_bridgeplay())
            .flatten()
            .unwrap_or_else(|| self.bridgeplay.clone())
    }

    /// Steam waits about a second before it starts the game. This starts Wine
    /// during that time. If Steam doesn't start the game, Wine closes by
    /// itself. If a file has changed, Bridgeplay will start the game, and
    /// would have to close this Wine first, so this doesn't start it. Steam's
    /// settings for the game aren't known yet. If those have changed,
    /// Bridgeplay closes it.
    fn start_wine_early(&self) {
        if self.bridgeplay_has_work() || !self.last_launch_ended_well() {
            return;
        }
        let Some(_lock) = self.lock_prefix() else {
            return;
        };
        let saved = fs::read(self.tool.join("launch")).unwrap_or_default();
        let Some(recorded) = after_key(&saved).and_then(parse) else {
            return;
        };
        let value = |name: &str| {
            let found = recorded.env.iter().find(|(key, _)| key == name);
            found.map(|(_, value)| PathBuf::from(value))
        };
        let (Some(wine), Some(server)) = (value("CX_ROOT"), value("WINESERVER")) else {
            return;
        };
        if value("WINEPREFIX") != Some(self.data().join("pfx")) {
            return;
        }
        let game = recorded.command.iter().find(|arg| is_game(arg));
        let files = game.and_then(|game| self.files_key(Path::new(game)));
        if !files.is_some_and(|files| saved.starts_with(files.as_bytes())) {
            return;
        }
        if !self.wine_is_ready(&recorded) {
            return;
        }
        let wine = wine.join("lib/wine/x86_64-unix/wine");
        let command = |program: &Path| {
            let mut command = Command::new(program);
            command
                .env_clear()
                .envs(recorded.env.iter().map(|(name, value)| (name, value)))
                .env("WINELOADER", &wine)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                // Steam mustn't treat this as part of the check.
                .process_group(0);
            command
        };
        // Wine stays ready for 30 seconds after its last program closes. Its
        // own services only stay open while another program is, so wait for
        // about 10 seconds. This fails if Wine is already open.
        let started = command(&server)
            .arg(format!("-p{WINE_STAYS_OPEN}"))
            .status()
            .is_ok_and(|status| status.success());
        if !started {
            return;
        }
        // The game only uses this Wine if it can tell that it's this one.
        if let Wine::Open(server) = self.wine_server() {
            let note = format!("{}\n{}\n", server.socket, seconds_now());
            let _ = write_file(&self.early_note(), &note);
        }
        let wait = format!("ping -n {} 127.0.0.1 >nul", EARLY_PROGRAM + 1);
        let _ = command(&wine).args(["cmd.exe", "/c", &wait]).spawn();
    }

    /// Steam's list of what to install, and the Wine files it's installed in.
    /// `None` if the list can't be read, so the check always runs.
    fn install_key(&self) -> Option<String> {
        if self.wants_full_launch() || self.bridgeplay_has_work() {
            return None;
        }
        let client = self.var("STEAM_COMPAT_CLIENT_INSTALL_PATH")?;
        // The list's path uses Windows separators.
        let list = self.args.get(2)?.to_str()?.replace('\\', "/");
        let list = fs::read_to_string(Path::new(client).join(list)).ok()?;
        let pfx = self.data().join("pfx");
        // Wine's saved settings change as it runs, so only check that they're
        // in the same place.
        Some(format!(
            "{}\n{}\n{}{}{}{list}",
            env!("CARGO_PKG_VERSION"),
            folder_id(&pfx)?,
            file_id(&self.bridgeplay.join("run")),
            file_id(&self.bridgeplay.join("build")),
            file_id(Path::new(self.args.get(1)?)),
        ))
    }

    fn start(&self) -> Result<i32> {
        listen_for_stop();
        self.turn_off_game_vsync();
        let saved = self.tool.join("launch");
        if let Some(status) = self.start_from_saved(&saved)? {
            return Ok(status);
        }
        let _ = fs::remove_file(&saved);
        self.start_with_bridgeplay(&saved)
    }

    /// Starts the game with the saved command. Returns `None` if Bridgeplay
    /// has to start it instead, because something has changed, or because it
    /// isn't certain that this is safe.
    fn start_from_saved(&self, saved: &Path) -> Result<Option<i32>> {
        let Ok(data) = fs::read(saved) else {
            return Ok(None);
        };
        // Nothing else can change the Wine files between checking them and
        // starting the game. Bridgeplay takes this lock itself, so it has to
        // be released before Bridgeplay runs.
        let Some(lock) = self.lock_prefix() else {
            self.log("full start, the Wine files are locked");
            return Ok(None);
        };
        let Some(recorded) = self.matching(&data) else {
            return Ok(None);
        };
        if !self.wine_is_ready(&recorded) {
            self.log("full start, Wine is in use");
            return Ok(None);
        }
        let began = SystemTime::now();
        let status = self.start_directly(&recorded, lock)?;
        // It's only reliable if the game draws something, so let Bridgeplay do
        // all of its steps next time.
        if status.is_none() || !self.drew_since(began) {
            let _ = fs::remove_file(saved);
            let _ = fs::remove_file(self.tool.join("install-check"));
        }
        Ok(status)
    }

    /// Returns the saved command if nothing it depends on has changed. The
    /// file is the key, two NULs, then the command.
    pub fn matching(&self, data: &[u8]) -> Option<Recorded> {
        let command = after_key(data)?;
        let key = &data[..data.len() - command.len() - 2];
        let same = key == self.launch_key()?.as_bytes();
        let recorded = same.then(|| parse(command)).flatten()?;
        let prefix = self.data().join("pfx");
        let ours = recorded
            .env
            .iter()
            .any(|(name, value)| name == "WINEPREFIX" && Path::new(value) == prefix);
        (ours && self.last_launch_ended_well()).then_some(recorded)
    }

    /// Everything that Bridgeplay's final command depends on. Returns `None`
    /// if Bridgeplay has work waiting, such as repairing the Wine files.
    pub fn launch_key(&self) -> Option<String> {
        if self.wants_full_launch() || self.bridgeplay_has_work() {
            return None;
        }
        let mut key = self.files_key(Path::new(self.args.get(1)?))?;
        key += &format!("{:?}\n{:?}\n", self.args, env::current_dir().ok()?);
        for (name, value) in &self.env {
            if affects_launch(name) {
                key += &format!("{name:?}={value:?}\n");
            }
        }
        Some(key)
    }

    /// The start of the launch key: every file that Bridgeplay's final command
    /// depends on. The rest of the key comes from Steam when it starts `game`.
    fn files_key(&self, game: &Path) -> Option<String> {
        let data = self.data();
        let support = &self.bridgeplay_data;
        let build = fs::read_to_string(self.bridgeplay.join("build")).ok()?;
        let engine = support.join(format!("runners/crossover-{}/CrossOver", build.trim()));
        let wine = engine.join("lib/wine");
        let backends = engine.join("lib/notproton-backends");
        let external = engine.join("lib/external");
        let app = support.join(format!("launchers/{GAME_ID}/Just Cause 3.app/Contents"));
        let system = data.join("pfx/drive_c/windows/system32");
        let mut files = vec![
            PathBuf::from("/System/Library/CoreServices/SystemVersion.plist"),
            self.bridgeplay.join("run"),
            self.bridgeplay.join("build"),
            self.bridgeplay.join("flavor"),
            support.join("overlay-shim.dylib"),
            support.join("gamecontrollerdb.txt"),
            support.join("gamecontrollerdb.merged.txt"),
            support.join("release-xinput-usb"),
            app.join("Info.plist"),
            app.join("MacOS/launcher"),
            app.join("MacOS/wine"),
            engine.join(".notproton-msync"),
            engine.join("bin/wineserver"),
            external.join("libd3dshared.dylib"),
            external.join("D3DMetal.framework/D3DMetal"),
            // The app links to what's in these folders, so adding or removing
            // a file matters.
            wine.clone(),
            wine.join("x86_64-unix"),
            wine.join("x86_64-unix/wine"),
            wine.join("x86_64-unix/ntdll.so"),
            // Wine updates its files if this is from another version.
            data.join("pfx/.update-timestamp"),
            data.join("notproton-build"),
            data.join("notproton-msync"),
            data.join("notproton-game-drive"),
            data.join("notproton-hidden-controllers"),
            // An install check doesn't get the game's launch options, so it
            // can undo the setting that this stands for, and then deletes it.
            data.join("notproton-disable-hidraw"),
        ];
        for dll in [
            "ntdll",
            "d3d10",
            "d3d10core",
            "d3d11",
            "d3d12",
            "dxgi",
            "winemetal",
            "nvapi",
            "nvapi64",
        ] {
            files.push(system.join(dll).with_extension("dll"));
        }
        // Only Bridgeplay's own steps read these. The sidebar's can hold a frame
        // limit or other pick that Steam hasn't moved to the launch options yet.
        let mut settings = self.fix_files().to_vec();
        settings.push(self.sidebar_file());
        files.extend_from_slice(&settings);
        let mut inside: Vec<_> = fs::read_dir(data.join("pfx/drive_c/Program Files (x86)/Steam"))
            .ok()?
            .filter_map(|file| Some(file.ok()?.path()))
            .filter(|path| path.is_file())
            .collect();
        inside.sort();
        files.extend(inside);

        // What Bridgeplay copies into the Wine files, from its Steam bridge
        // and from Wine itself. Updating it in place changes nothing else.
        let mut sources = vec![
            engine.join("share/wine/wine.inf"),
            wine.join("x86_64-unix/lsteamclient.so"),
        ];
        for folder in ["x86_64-windows", "i386-windows"] {
            for dll in [
                "ntdll",
                "lsteamclient",
                "d3d10",
                "d3d10core",
                "d3d11",
                "d3d12",
                "dxgi",
                "winemetal",
                "nvapi",
                "nvapi64",
                "nvngx",
            ] {
                sources.push(wine.join(folder).join(dll).with_extension("dll"));
            }
        }
        add_files_inside(&support.join("bridge"), &mut sources).ok()?;
        // DXMT, DXVK and the other graphics. An older engine has none.
        if backends.exists() {
            add_files_inside(&backends, &mut sources).ok()?;
        }

        let mut key = format!("{}\n{}\n", env!("CARGO_PKG_VERSION"), env::consts::ARCH);
        key += &folder_id(&data.join("pfx"))?;
        // Adding or removing a file here, such as a mod, changes its folder.
        key += &file_id(game.parent()?);
        key += &file_id(game);
        for file in files {
            key += &file_id(&file);
        }
        // Bridgeplay ignores a sidebar file that's a link, and only checks the
        // size of a per-game file that isn't one. So the same contents can
        // count in one form and not the other.
        for file in settings {
            key += &format!("{file:?} is a link: {}\n", file.is_symlink());
        }
        for source in sources {
            key += &source_id(&source);
        }
        // The app has to use the same file as Wine does, or the game loads two
        // copies of it. A new file with the same contents isn't the same file.
        let is_linked = is_same_file(
            &app.join("MacOS/ntdll.so"),
            &wine.join("x86_64-unix/ntdll.so"),
        );
        key += &format!("ntdll.so linked: {is_linked}\n{}\n", self.cpp_runtimes());
        // Bridgeplay only reads the first line, the graphics it uses. The
        // second says why it chose them, and each install check changes it.
        let backend = data.join("notproton-backend");
        let graphics = fs::read_to_string(&backend).ok();
        let graphics = graphics.as_deref().and_then(|text| text.lines().next());
        key += &format!("{backend:?} {graphics:?}\n");
        Some(key)
    }

    /// Whether Bridgeplay has work waiting, such as repairing the Wine files.
    fn bridgeplay_has_work(&self) -> bool {
        let data = self.data();
        let pfx = data.join("pfx");
        let Ok(mut files) = fs::read_dir(&data) else {
            return true;
        };
        // Bridgeplay was interrupted while it replaced or set up the Wine
        // files, or while it moved the user's folders inside them.
        let was_interrupted = files.any(|file| {
            file.map_or(true, |file| {
                let name = file.file_name();
                let name = name.as_bytes();
                name.starts_with(b"pfx.replaced.") || name.starts_with(b"pfx.seeding.")
            })
        });
        was_interrupted
            || [
                data.join("notproton-switch"),
                data.join("notproton-rebuild"),
                pfx.join("drive_c/users/.notproton-fold-moving"),
            ]
            .iter()
            .any(|waiting| fs::symlink_metadata(waiting).is_ok())
            || !has_core_files(&pfx)
    }

    /// Whether Bridgeplay's last launch of the game ended in one of the ways
    /// that lets Bridgeplay skip steps in the next one. If it crashed, or
    /// nothing was saved about it, Bridgeplay does all of them.
    fn last_launch_ended_well(&self) -> bool {
        let last = fs::read_to_string(self.data().join("bridgeplay-last-launch"));
        let last = last.unwrap_or_default();
        let code = last.lines().find_map(|line| line.strip_prefix("code="));
        matches!(code, Some("ok" | "quit_early" | "stopped_from_steam"))
    }

    /// Whether each part of Microsoft's C++ runtime is missing, Wine's own, or
    /// Microsoft's, decided as Bridgeplay does. An install check can replace
    /// Wine's own.
    fn cpp_runtimes(&self) -> String {
        let system = self.data().join("pfx/drive_c/windows/system32");
        let kind = |name: &str| {
            let path = system.join(name).with_extension("dll");
            if !path.is_file() {
                return "missing";
            }
            let mut mark = [0; 16];
            let read = fs::File::open(path).and_then(|dll| dll.read_exact_at(&mut mark, 64));
            if read.is_ok() && &mark == b"Wine builtin DLL" {
                "wine"
            } else {
                "native"
            }
        };
        CPP_RUNTIMES
            .map(|name| format!("{name}={}", kind(name)))
            .join(" ")
    }

    /// Bridgeplay's setting that runs all of its steps on every launch.
    fn wants_full_launch(&self) -> bool {
        let set = |name: &str| self.var(name) == Some(OsStr::new("1"));
        set("BRIDGEPLAY_FULL_LAUNCH") || set("NOTPROTON_FULL_LAUNCH")
    }

    /// Runs the command Bridgeplay last used, with Steam's current details.
    /// Returns `None` if it couldn't start.
    fn start_directly(&self, recorded: &Recorded, lock: fs::File) -> Result<Option<i32>> {
        let (program, args) = recorded
            .command
            .split_first()
            .ok_or("The saved launch command is empty.")?;
        let mut command = Command::new(program);
        command
            .args(args)
            .env_clear()
            .envs(recorded.env.iter().map(|(name, value)| (name, value)))
            .envs(self.env.iter().filter(|(name, _)| from_steam(name)))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // macOS deletes this folder when the Mac restarts.
        if let Ok(temp) = run(Command::new("/usr/bin/getconf").arg("DARWIN_USER_TEMP_DIR")) {
            block_loader_links(Path::new(program), Path::new(temp.trim()));
        }
        // Only watch a game process this launch starts, not one left over.
        let old_games = self.game_processes();
        // The game could draw before this program gets to run again.
        let began = SystemTime::now();
        let Ok(mut game) = command.spawn() else {
            self.log("couldn't start");
            return Ok(None);
        };
        // Like Bridgeplay, only hold this until the game starts.
        drop(lock);
        self.log_at("start", began);
        // Like Bridgeplay, keep the Mac awake while the game is open.
        let _ = Command::new("/usr/bin/caffeinate")
            .args(["-d", "-i", "-w", &game.id().to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();

        let mut stopped = None;
        // After the game quits, Wine keeps its services and Bridgeplay's Steam
        // helper open for 30 seconds, and Steam waits for them. So once the
        // game has quit, close them.
        let mut game_pid = None;
        let mut game_quit = false;
        let mut last_look = Instant::now();
        let status = loop {
            if !game_quit && game_pid.is_none() && last_look.elapsed() > Duration::from_millis(500)
            {
                game_pid = self
                    .game_processes()
                    .into_iter()
                    .find(|pid| !old_games.contains(pid));
                last_look = Instant::now();
            }
            // SAFETY: signal 0 only checks whether the process is still there.
            if let Some(pid) = game_pid
                && unsafe { kill(pid, 0) } != 0
            {
                self.log("game quit");
                self.close_wine(recorded);
                game_pid = None;
                game_quit = true;
            }
            if STOP.swap(false, Ordering::Relaxed) {
                self.log("stopping");
                self.stop_game();
                self.close_wine(recorded);
                stopped = Some(Instant::now());
            }
            // If Wine couldn't close it, close the program this started.
            if stopped.is_some_and(|time| time.elapsed() > Duration::from_secs(5)) {
                let _ = game.kill();
                stopped = None;
            }
            if let Some(status) = check(&mut game)? {
                break status;
            }
            thread::sleep(Duration::from_millis(2));
        };
        // Close anything the game left running, as Bridgeplay does.
        self.close_wine(recorded);
        self.log("ended");
        Ok(Some(exit_code(status)))
    }

    fn closing_lock(&self) -> io::Result<fs::File> {
        fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.tool.join("closing.lock"))
    }

    /// Closes the game itself straight away. Wine closes it too, but more
    /// slowly, and Steam only says the game has closed about two seconds after
    /// its last process ends. Only a game using this Wine prefix is closed.
    fn stop_game(&self) {
        for pid in self.game_processes() {
            // SAFETY: this only sends a signal to the game's own process.
            unsafe { kill(pid, SIGKILL) };
        }
    }

    /// The game's own Windows process, but only if it uses this Wine prefix.
    fn game_processes(&self) -> Vec<c_int> {
        let prefix = self.data().join("pfx");
        let wanted = [b"WINEPREFIX=".as_slice(), prefix.as_os_str().as_bytes()].concat();
        let pattern = r"^[A-Za-z]:\\.*\\JustCause3\.exe";
        let found = run(Command::new("/usr/bin/pgrep").args(["-f", pattern])).unwrap_or_default();
        found
            .lines()
            .filter_map(|pid| pid.parse::<c_int>().ok())
            .filter(|&pid| environment(pid).contains(&wanted))
            .collect()
    }

    /// Closes this game's Wine, which closes the game and everything else it
    /// started at once. Only this game's Wine prefix is affected. This runs in
    /// the background, because Wine can take most of a second to save its
    /// settings, and Steam doesn't need to wait for that. Wine's command keeps
    /// the lock until it finishes, even after this exits.
    fn close_wine(&self, recorded: &Recorded) {
        let server = recorded.env.iter().find(|(name, _)| name == "WINESERVER");
        let (Some((_, server)), Ok(lock)) = (server, self.closing_lock()) else {
            return;
        };
        // If it's already closing, don't start again.
        if lock.try_lock().is_ok() {
            let _ = Command::new(server)
                .arg("-k")
                .env_clear()
                .envs(recorded.env.iter().map(|(name, value)| (name, value)))
                .stdin(Stdio::from(lock))
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0)
                .spawn();
        }
    }

    /// Bridgeplay's own lock on the game's Wine files, which it holds while it
    /// prepares them. `None` if another launch has it, or if Bridgeplay's app
    /// is replacing the files. It's released when the file is dropped, and
    /// programs that this starts don't keep it.
    fn lock_prefix(&self) -> Option<fs::File> {
        let data = self.data();
        let rebuild = data.join(".notproton-rebuild.lock");
        if fs::symlink_metadata(&rebuild).is_ok() {
            open_lock(&rebuild)?.try_lock().ok()?;
        }
        let lock = open_lock(&data.join(".notproton-prefix.lock"))?;
        lock.try_lock().ok()?;
        Some(lock)
    }

    /// Finds Wine's server for the game's Wine files, the way Wine does.
    fn wine_server(&self) -> Wine {
        let Ok(pfx) = fs::metadata(self.data().join("pfx")) else {
            return Wine::Unknown;
        };
        let folder = format!("server-{:x}-{:x}", pfx.dev(), pfx.ino());
        let folder = self.wine_servers.join(folder);
        let user = user_id();
        for folder in [&self.wine_servers, &folder] {
            match fs::symlink_metadata(folder) {
                Ok(found) if found.is_dir() && found.uid() == user => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Wine::Closed,
                _ => return Wine::Unknown,
            }
        }
        // A server holds this lock for as long as it runs.
        let pid = match lock_owner(&folder.join("lock")) {
            Ok(Some(pid)) => pid,
            Ok(None) => return Wine::Closed,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Wine::Closed,
            Err(_) => return Wine::Unknown,
        };
        match fs::symlink_metadata(folder.join("socket")) {
            Ok(socket) if socket.file_type().is_socket() && socket.uid() == user => {
                let socket = format!(
                    "{}:{}:{}",
                    socket.dev(),
                    socket.ino(),
                    socket.st_birthtime()
                );
                Wine::Open(WineServer { pid, socket })
            }
            _ => Wine::Unknown,
        }
    }

    /// Whether the game can start now. Either Wine is closed, or it's the Wine
    /// that this launcher started early for the game. After an install check,
    /// Bridgeplay leaves its own Wine open, and this closes it first. Any other
    /// Wine is left for Bridgeplay to deal with.
    fn wine_is_ready(&self, recorded: &Recorded) -> bool {
        match self.wine_server() {
            Wine::Unknown => false,
            Wine::Closed => {
                // These are about a Wine that has closed since.
                let _ = fs::remove_file(self.check_note());
                let _ = fs::remove_file(self.early_note());
                true
            }
            Wine::Open(server) => {
                self.started_early(&server) || self.close_check_wine(recorded, &server)
            }
        }
    }

    /// Where Bridgeplay describes the Wine that an install check left open.
    fn check_note(&self) -> PathBuf {
        self.data().join("bridgeplay-warm-server")
    }

    /// Where `start_wine_early` describes the Wine that it started.
    fn early_note(&self) -> PathBuf {
        self.tool.join("early-wine")
    }

    /// Whether `start_wine_early` started this server, for the game that's
    /// starting now. An older one would have closed, unless another program is
    /// using it.
    fn started_early(&self, server: &WineServer) -> bool {
        let note = own_note(&self.early_note()).unwrap_or_default();
        let mut lines = note.lines();
        lines.next() == Some(&server.socket)
            && lines
                .next()
                .and_then(seconds_since)
                .is_some_and(|age| age <= EARLY_PROGRAM + WINE_STAYS_OPEN)
    }

    /// After an install check, Bridgeplay leaves its Wine open for the game,
    /// and saves a note about it. It can have the check's settings instead of
    /// the game's, such as for controllers, and only Bridgeplay's own steps
    /// compare them. So this closes it, as Bridgeplay does if they differ.
    ///
    /// The note can be older than the Wine that's open now, which could belong
    /// to anything. This only closes the exact one in the note, and only if
    /// nothing else has started using it. Returns whether it has closed.
    fn close_check_wine(&self, recorded: &Recorded, server: &WineServer) -> bool {
        let program = recorded.env.iter().find(|(name, _)| name == "WINESERVER");
        let (Some((_, program)), Some(note)) = (program, own_note(&self.check_note())) else {
            return false;
        };
        if !self.is_check_wine(&note, Path::new(program), server) || self.is_in_use(server) {
            return false;
        }
        let closed = Command::new(program)
            .arg("-k")
            .env_clear()
            .envs(recorded.env.iter().map(|(name, value)| (name, value)))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        // Without the note, nothing could tell whose Wine this is, so only
        // delete it once Wine has closed.
        let closed = closed && matches!(self.wine_server(), Wine::Closed);
        if closed {
            let _ = fs::remove_file(self.check_note());
        }
        closed
    }

    /// Whether Bridgeplay's note is about this server. This compares what
    /// Bridgeplay does, except for settings that only matter for using the
    /// server rather than closing it.
    fn is_check_wine(&self, note: &str, program: &Path, server: &WineServer) -> bool {
        let pfx = fs::metadata(self.data().join("pfx"));
        let build = fs::read_to_string(self.bridgeplay.join("build"));
        let (Ok(pfx), Ok(build), Ok(program)) = (pfx, build, fs::metadata(program)) else {
            return false;
        };
        // `None` if it's missing or given twice.
        let value = |wanted: &str| {
            let mut found = note
                .lines()
                .filter_map(|line| line.split_once('='))
                .filter(|(name, _)| *name == wanted);
            let (_, value) = found.next()?;
            found.next().is_none().then_some(value)
        };
        let program = format!(
            "{}:{} {}:{}.{:09}",
            program.dev(),
            program.ino(),
            program.size(),
            program.mtime(),
            program.mtime_nsec()
        );
        let expected = [
            ("version", "1".to_string()),
            ("uid", user_id().to_string()),
            ("build", build.trim().to_string()),
            ("arch", "x86_64-unix".to_string()),
            ("server", program),
            ("prefix", format!("{}:{}", pfx.dev(), pfx.ino())),
            ("sock", server.socket.clone()),
        ];
        expected
            .iter()
            .all(|(name, wanted)| value(name) == Some(wanted))
            // By now, it would have closed if nothing else were using it.
            && value("ended")
                .and_then(seconds_since)
                .is_some_and(|age| age <= WINE_STAYS_OPEN)
    }

    /// Whether any program is using this server, other than Wine's own
    /// services. Also true if that can't be checked.
    fn is_in_use(&self, server: &WineServer) -> bool {
        let pfx = self.data().join("pfx");
        let uses_it = |details: &[Vec<u8>]| {
            details
                .iter()
                .filter_map(|item| item.strip_prefix(b"WINEPREFIX="))
                .any(|path| is_same_file(Path::new(OsStr::from_bytes(path)), &pfx))
        };
        // Some Macs don't show other programs' environments.
        if !uses_it(&process_details(server.pid).1) {
            return true;
        }
        let Ok(running) = run(Command::new("/bin/ps").args(["-x", "-o", "pid="])) else {
            return true;
        };
        running
            .lines()
            .filter_map(|pid| pid.trim().parse::<c_int>().ok())
            .filter(|&pid| pid != server.pid)
            .any(|pid| {
                let (_, details) = process_details(pid);
                uses_it(&details) && !is_wine_service(&details)
            })
    }

    /// Starting Wine while the last session is still closing could fail or
    /// lose its settings. This gives up after ten seconds, in case it's stuck.
    fn wait_for_wine_to_close(&self) {
        let Ok(lock) = self.closing_lock() else {
            return;
        };
        let began = Instant::now();
        while lock.try_lock().is_err() && began.elapsed() < Duration::from_secs(10) {
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Lets Bridgeplay do all of its usual steps. If the game draws something,
    /// saves the final command for next time.
    fn start_with_bridgeplay(&self, saved: &Path) -> Result<i32> {
        let record = self.tool.join("launch.partial");
        let _ = fs::remove_file(&record);
        let folder = self
            .copy_bridgeplay()
            .unwrap_or_else(|| self.bridgeplay.clone());
        let began = SystemTime::now();
        let mut game = self
            .bridgeplay_command(&folder)
            .env("JUSTONMAC_RECORD", &record)
            .spawn()
            .map_err(|error| failed("run", &folder, error))?;
        // Bridgeplay can change files that the key covers, so this has to be
        // the key from after its steps, when it saves the command. If anything
        // changes while the game is open, the command might not match.
        let mut key_at_start = None;
        let status = loop {
            if STOP.swap(false, Ordering::Relaxed) {
                // SAFETY: this process hasn't been waited for, so its number
                // can't belong to another one.
                unsafe { kill(game.id() as c_int, SIGTERM) };
            }
            if let Some(status) = check(&mut game)? {
                break status;
            }
            if key_at_start.is_none() && record.exists() {
                key_at_start = Some(self.launch_key());
            }
            thread::sleep(Duration::from_millis(10));
        };
        if let Ok(command) = fs::read(&record)
            && parse(&command).is_some()
            && self.drew_since(began)
            && let Some(key) = self.launch_key()
            && key_at_start == Some(Some(key.clone()))
        {
            let data = [key.as_bytes(), b"\0\0", &command].concat();
            let _ = write_private(&record, &data).and_then(|()| fs::rename(&record, saved));
        }
        let _ = fs::remove_file(&record);
        Ok(exit_code(status))
    }

    /// Copies Bridgeplay's tool, and changes the copy to save its command.
    /// Bridgeplay's own files are never changed. Its folder name stays the
    /// same, because the script uses it.
    pub fn copy_bridgeplay(&self) -> Option<PathBuf> {
        let script = fs::read_to_string(self.bridgeplay.join("run")).ok()?;
        if script.matches(START).count() != 1 {
            return None;
        }
        let copies = self.tool.join("recorder");
        let copy = copies.join(self.bridgeplay.file_name()?);
        let _ = fs::remove_dir_all(&copies);
        fs::create_dir_all(&copy).ok()?;
        for file in fs::read_dir(&self.bridgeplay).ok()? {
            let path = file.ok()?.path();
            if path.is_file() && !path.ends_with("run") {
                fs::copy(&path, copy.join(path.file_name()?)).ok()?;
            }
        }
        let run = copy.join("run");
        fs::write(&run, script.replace(START, &format!("{SAVE}{START}"))).ok()?;
        fs::set_permissions(&run, fs::Permissions::from_mode(0o755)).ok()?;
        Some(copy)
    }

    /// Whether the game has drawn anything since `began`, based on the log
    /// that each launch replaces.
    fn drew_since(&self, began: SystemTime) -> bool {
        let log = self
            .bridgeplay_data
            .join(format!("launchers/{GAME_ID}/bridgeplay-wine.log"));
        let began = began.duration_since(UNIX_EPOCH).unwrap_or_default();
        let text = fs::read(log).unwrap_or_default();
        drew_after(&String::from_utf8_lossy(&text), began.as_millis())
    }

    /// Saves when each step happened, for tools/load-times.py.
    fn log(&self, step: &str) {
        self.log_at(step, SystemTime::now());
    }

    fn log_at(&self, step: &str, time: SystemTime) {
        let path = self.data().join("justonmac-launch.log");
        let is_big = fs::metadata(&path).is_ok_and(|file| file.len() > 64 * 1024);
        let now = time.duration_since(UNIX_EPOCH).unwrap_or_default();
        let _ = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .append(!is_big)
            .truncate(is_big)
            .open(path)
            .and_then(|mut file| writeln!(file, "{} {step}", now.as_millis()));
    }
}

/// Gives `each` the lines of one of Bridgeplay's settings files, if Bridgeplay
/// would read it: a regular file, or a link to one, of at most `limit` bytes.
/// Like Bridgeplay, this checks a link's own size, not its file's, so the file
/// can be any size.
fn read_settings(path: &Path, limit: u64, each: impl FnMut(&str)) {
    // Opening another kind of file, such as a pipe, could wait forever.
    let is_read =
        path.is_file() && fs::symlink_metadata(path).is_ok_and(|file| file.len() <= limit);
    if is_read && let Ok(file) = fs::File::open(path) {
        settings_lines(BufReader::new(file), each);
    }
}

/// Gives `each` every line, read as Bridgeplay's shell reads it: without the
/// spaces around it, and only up to a NUL. Lines too long to hold a setting are
/// skipped, so this never holds much of the file at once.
pub fn settings_lines(mut file: impl BufRead, mut each: impl FnMut(&str)) {
    let is_space = |byte: u8| byte.is_ascii_whitespace() || byte == b'\x0b';
    let mut line = Vec::new();
    let mut ended = false;
    let mut too_long = false;
    loop {
        let part = match file.fill_buf() {
            Ok(part) => part,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            // Like the shell, stop here and keep what came before.
            Err(_) => &[],
        };
        let at_end = part.is_empty();
        let new_line = part.iter().position(|&byte| byte == b'\n');
        let text = &part[..new_line.unwrap_or(part.len())];
        for &byte in text {
            if ended || too_long {
                break;
            }
            let is_padding = is_space(byte) && (line.is_empty() || line.len() == LONGEST_LINE);
            if byte == 0 {
                ended = true;
            } else if !is_padding {
                too_long = line.len() == LONGEST_LINE;
                if !too_long {
                    line.push(byte);
                }
            }
        }
        let used = new_line.map_or(part.len(), |at| at + 1);
        file.consume(used);
        if at_end || new_line.is_some() {
            while line.last().is_some_and(|&byte| is_space(byte)) {
                line.pop();
            }
            if !too_long && !line.is_empty() {
                // Bridgeplay doesn't need the file to be valid UTF-8.
                each(&String::from_utf8_lossy(&line));
            }
            line.clear();
            ended = false;
            too_long = false;
        }
        if at_end {
            return;
        }
    }
}

/// A line of one of Bridgeplay's per-game files, read as Bridgeplay reads it:
/// the key, without BRIDGEPLAY_, and the value. `None` for comments and keys
/// that Bridgeplay rejects, such as `NOTPROTON_FPS_LIMIT` or `FPS_LIMIT =60`.
/// Bridgeplay also rejects values with quotes, `$(`, backticks or control
/// characters, or over 1024 characters.
fn fix_setting(line: &str) -> Option<(&str, &str)> {
    let (key, value) = line.split_once('=')?;
    let key_is_valid = key.starts_with(|c: char| c.is_ascii_uppercase())
        && key
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
    let value_is_valid = value.len() <= 1024
        && !value.contains(['`', '"', '\''])
        && !value.contains("$(")
        && !value.chars().any(char::is_control);
    let key = match key.strip_prefix("BRIDGEPLAY_") {
        Some(short @ ("FPS_LIMIT" | "FPS_LIMIT_OFF" | "FRAMEGEN" | "SUSTAINED")) => short,
        _ => key,
    };
    (key_is_valid && value_is_valid).then_some((key, value))
}

/// 0 or 1, as Bridgeplay's files take for FPS_LIMIT_OFF and SUSTAINED.
fn is_switch(value: &str) -> bool {
    matches!(value, "0" | "1")
}

/// The frame generation values Bridgeplay's files accept: 0 (off), 1, 2, 3
/// or adaptive.
fn is_frame_generation_setting(value: &str) -> bool {
    matches!(value, "0" | "1" | "2" | "3" | "adaptive")
}

/// Off, as Bridgeplay reads a launch option: empty, 0, off, false or no, in
/// any case.
fn is_off(value: &OsStr) -> bool {
    let value = value.to_string_lossy().to_ascii_lowercase();
    matches!(value.as_str(), "" | "0" | "off" | "false" | "no")
}

/// Bridgeplay's frame limits: 0 (none), display, half, or 10 to 360 FPS.
fn is_frame_limit(value: &str) -> bool {
    let number = !value.starts_with('0')
        && value.bytes().all(|b| b.is_ascii_digit())
        && value
            .parse::<u16>()
            .is_ok_and(|fps| (10..=360).contains(&fps));
    matches!(value, "0" | "display" | "half") || number
}

/// Where the 0 or 1 of the game's VSync setting is, if it's there exactly once.
pub fn vsync_value(settings: &str) -> Option<usize> {
    let key = "\"DisplayVSync\"";
    if settings.matches(key).count() != 1 {
        return None;
    }
    let after = settings.find(key)? + key.len();
    let rest = &settings[after..];
    let colon = rest.trim_start();
    let value = colon.strip_prefix(':')?.trim_start();
    let at = settings.len() - value.len();
    let digit = value.as_bytes().first()?;
    // The whole value, not the start of a number such as 1.5 or 1e1.
    let ends = value
        .as_bytes()
        .get(1)
        .is_none_or(|next| matches!(next, b',' | b'}' | b' ' | b'\t' | b'\r' | b'\n'));
    (matches!(digit, b'0' | b'1') && ends).then_some(at)
}

pub fn drew_after(log: &str, milliseconds: u128) -> bool {
    log.lines()
        .filter(|line| line.contains("hook_next_drawable") && line.contains("drawable=yes"))
        .filter_map(|line| line.rsplit_once("t=")?.1.trim().parse::<u128>().ok())
        .any(|time| time >= milliseconds)
}

/// Variables such as SteamAppId and SteamUser, but not STEAM_COMPAT_APP_ID.
fn from_steam(name: &OsStr) -> bool {
    name.as_bytes().starts_with(b"Steam")
}

/// Whether Bridgeplay uses this variable to build its final command.
fn affects_launch(name: &OsStr) -> bool {
    let families = [
        "STEAM_",
        "BRIDGEPLAY_",
        "NOTPROTON_",
        "SDL_",
        "WINE",
        "CX_",
        "ROSETTA_",
        "FEX_",
        "DYLD_",
        "D3DM_",
        "DXMT_",
        "DXVK_",
        "VKD3D_",
        "MVK_",
        "MTL_",
        "STAGING_",
        "LC_",
    ];
    let single = [
        "HOME",
        "USER",
        "LOGNAME",
        "SHELL",
        "TMPDIR",
        "PATH",
        "LANG",
        "TZ",
        "__CF_USER_TEXT_ENCODING",
    ];
    let name = name.to_string_lossy();
    single.contains(&name.as_ref()) || families.iter().any(|family| name.starts_with(family))
}

/// Stops Wine from starting the game from a link outside its app, which would
/// turn off Game Mode. Wine keeps those links in a folder named after its
/// program, so Bridgeplay makes that folder empty and read-only at each full
/// launch, if the app holds its own copy of Wine's program. This does the same.
pub fn block_loader_links(launcher: &Path, temp: &Path) {
    let wine = launcher.with_file_name("wine");
    let ntdll = launcher.with_file_name("ntdll.so");
    let setting = format!("export WINELOADER=\"{}\"", wine.display());
    let uses_wine = fs::read_to_string(launcher).is_ok_and(|script| script.contains(&setting));
    // Otherwise, this is a link.
    let holds_ntdll = fs::symlink_metadata(ntdll).is_ok_and(|file| file.is_file());
    let Ok(file) = fs::metadata(&wine) else {
        return;
    };
    if !uses_wine || !holds_ntdll {
        return;
    }
    let folder = temp.join(format!(
        "winetemp-{}-{}-{}-{}",
        file.ino(),
        file.size(),
        file.mtime(),
        file.mtime_nsec()
    ));
    let allow = |mode| fs::set_permissions(&folder, fs::Permissions::from_mode(mode));
    match fs::symlink_metadata(&folder) {
        Ok(found) if !found.is_dir() => return,
        Ok(_) => {
            let _ = allow(0o700);
            for link in fs::read_dir(&folder).into_iter().flatten().flatten() {
                let _ = fs::remove_file(link.path());
            }
        }
        Err(_) => {
            let _ = fs::create_dir(&folder);
        }
    }
    let _ = allow(0o500);
}

fn is_game(arg: &OsStr) -> bool {
    arg.as_bytes().ends_with(b"JustCause3.exe")
}

fn after_key(data: &[u8]) -> Option<&[u8]> {
    let end = data.windows(2).position(|pair| pair == b"\0\0")?;
    Some(&data[end + 2..])
}

/// Reads NUL-separated variables, then the command.
pub fn parse(data: &[u8]) -> Option<Recorded> {
    let items: Vec<_> = data.strip_suffix(b"\0")?.split(|&byte| byte == 0).collect();
    let is_name = |name: &[u8]| {
        !name.is_empty()
            && !name[0].is_ascii_digit()
            && name.iter().all(|&b| b == b'_' || b.is_ascii_alphanumeric())
    };
    let mut env = Vec::new();
    let mut command = Vec::new();
    for item in items {
        let equals = item.iter().position(|&byte| byte == b'=');
        match equals {
            Some(at) if command.is_empty() && is_name(&item[..at]) => env.push((
                OsString::from_vec(item[..at].to_vec()),
                OsString::from_vec(item[at + 1..].to_vec()),
            )),
            _ => command.push(OsString::from_vec(item.to_vec())),
        }
    }
    // Each name once, so every check sees the value the game gets.
    let mut names: Vec<_> = env.iter().map(|(name, _)| name).collect();
    names.sort();
    if names.windows(2).any(|pair| pair[0] == pair[1]) {
        return None;
    }
    let has = |wanted: &str| env.iter().any(|(name, _)| name == wanted);
    let complete = has("WINEPREFIX") && has("WINESERVER");
    let runs_game = command.len() > 1
        && Path::new(&command[0]).is_absolute()
        && command.iter().any(|arg| is_game(arg));
    (complete && runs_game).then_some(Recorded { env, command })
}

/// Changes if the file is edited. Missing files count too. Bridgeplay
/// rewrites some files whenever Steam opens, so small files are compared by
/// what's in them. Large ones, such as Wine's libraries, are compared by
/// their size, time and place on disk, so reading them doesn't slow the start.
/// The disk's own number isn't included, as it can change when the Mac restarts.
fn file_id(path: &Path) -> String {
    const SMALL: u64 = 1024 * 1024;
    match fs::metadata(path) {
        Ok(file) if file.is_file() && file.size() <= SMALL => match fs::read(path) {
            Ok(data) => {
                let mut hasher = DefaultHasher::new();
                data.hash(&mut hasher);
                let mode = file.mode() & 0o7777;
                format!("{path:?} {} {mode:o} {:x}\n", data.len(), hasher.finish())
            }
            Err(_) => format!("{path:?} unreadable\n"),
        },
        Ok(file) => format!(
            "{path:?} {} {} {}.{}\n",
            file.ino(),
            file.size(),
            file.mtime(),
            file.mtime_nsec()
        ),
        Err(_) => format!("{path:?} missing\n"),
    }
}

/// Like `file_id`, for the files that Bridgeplay copies or links from. Like
/// Bridgeplay, this includes when anything about the file last changed, which
/// shows an update that kept its size and date. Bridgeplay's launches don't
/// affect that, except for ntdll.so, which each one can link to.
fn source_id(path: &Path) -> String {
    let link = fs::read_link(path).ok();
    match fs::metadata(path) {
        Ok(file) => format!(
            "{path:?} {link:?} {} {} {}.{} {}.{}\n",
            file.ino(),
            file.size(),
            file.mtime(),
            file.mtime_nsec(),
            file.ctime(),
            file.ctime_nsec()
        ),
        Err(_) => format!("{path:?} {link:?} missing\n"),
    }
}

/// Adds every file in `folder` and the folders in it, in order. Links are
/// added, not followed.
fn add_files_inside(folder: &Path, files: &mut Vec<PathBuf>) -> io::Result<()> {
    let mut inside = fs::read_dir(folder)?.collect::<io::Result<Vec<_>>>()?;
    inside.sort_by_key(fs::DirEntry::file_name);
    for file in inside {
        if file.file_type()?.is_dir() {
            add_files_inside(&file.path(), files)?;
        } else {
            files.push(file.path());
        }
    }
    Ok(())
}

fn is_same_file(one: &Path, other: &Path) -> bool {
    match (fs::metadata(one), fs::metadata(other)) {
        (Ok(one), Ok(other)) => (one.dev(), one.ino()) == (other.dev(), other.ino()),
        _ => false,
    }
}

/// Whether Wine finished setting up these files. Bridgeplay checks for the
/// same DLLs before every launch, through Wine's own link to its C: drive.
fn has_core_files(pfx: &Path) -> bool {
    let settings = ["system.reg", "user.reg", "userdef.reg"]
        .iter()
        .all(|name| {
            fs::symlink_metadata(pfx.join(name)).is_ok_and(|file| file.is_file() && file.len() > 0)
        });
    let windows = pfx.join("dosdevices/c:/windows");
    let has_dlls = |folder: &str| {
        CORE_DLLS.iter().all(|dll| {
            windows
                .join(folder)
                .join(dll)
                .with_extension("dll")
                .is_file()
        })
    };
    settings && has_dlls("system32") && (!windows.join("syswow64").is_dir() || has_dlls("syswow64"))
}

/// Which disk volume a file is on. A copy of a volume can keep every file's
/// number and dates, but has its own UUID. `None` if the volume has no UUID.
pub fn volume_id(path: &Path) -> Option<String> {
    const VOLUME_INFO: u32 = 0x8000_0000;
    const VOLUME_UUID: u32 = 0x0004_0000;
    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let wanted = AttributeList {
        count: 5,
        reserved: 0,
        common: 0,
        volume: VOLUME_INFO | VOLUME_UUID,
        folder: 0,
        file: 0,
        fork: 0,
    };
    // The length of the result, then the UUID.
    let mut found = [0u32; 5];
    let length = size_of_val(&found);
    // SAFETY: the path ends with a NUL, and the buffer and its length match.
    let result =
        unsafe { getattrlist(path.as_ptr(), &wanted, found.as_mut_ptr().cast(), length, 0) };
    let uuid = &found[1..];
    if result != 0 || found[0] as usize != length || uuid.iter().all(|&part| part == 0) {
        return None;
    }
    let bytes = uuid.iter().flat_map(|part| part.to_ne_bytes());
    Some(bytes.map(|byte| format!("{byte:02x}")).collect())
}

/// Opens one of Bridgeplay's locks. Like Bridgeplay, this refuses anything
/// but a regular file.
fn open_lock(path: &Path) -> Option<fs::File> {
    const NO_LINKS: c_int = 0x100;
    if fs::symlink_metadata(path).is_ok_and(|file| !file.is_file()) {
        return None;
    }
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .custom_flags(NO_LINKS)
        .open(path)
        .ok()
}

/// The program that holds the lock on a Wine server's lock file.
fn lock_owner(path: &Path) -> io::Result<Option<c_int>> {
    const GET_LOCK: c_int = 7;
    const UNLOCKED: i16 = 2;
    const WRITE_LOCK: i16 = 3;
    let file = fs::File::open(path)?;
    let mut lock = FileLock {
        start: 0,
        length: 1,
        pid: 0,
        kind: WRITE_LOCK,
        whence: 0,
    };
    // SAFETY: the file is open, and this only fills in the lock's details.
    if unsafe { fcntl(file.as_raw_fd(), GET_LOCK, &raw mut lock) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((lock.kind != UNLOCKED).then_some(lock.pid))
}

/// A note that this user wrote. Like Bridgeplay, this ignores links and files
/// over 64 KiB.
fn own_note(path: &Path) -> Option<String> {
    let note = fs::symlink_metadata(path).ok()?;
    let is_ours = note.is_file() && note.uid() == user_id() && note.len() <= 65536;
    is_ours.then(|| fs::read_to_string(path).ok()).flatten()
}

fn user_id() -> u32 {
    // SAFETY: this only returns the user's number.
    unsafe { getuid() }
}

fn seconds_now() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.unwrap_or_default().as_secs()
}

/// `None` if it isn't a time, or hasn't happened yet.
fn seconds_since(time: &str) -> Option<u64> {
    seconds_now().checked_sub(time.parse().ok()?)
}

/// Whether a program is one that Wine runs by itself.
fn is_wine_service(details: &[Vec<u8>]) -> bool {
    let item = |at: usize| {
        let item = details.get(at).map(Vec::as_slice).unwrap_or_default();
        String::from_utf8_lossy(item).to_ascii_lowercase()
    };
    match item(0).strip_prefix(r"c:\windows\system32\") {
        Some(
            "services.exe" | "winedevice.exe" | "plugplay.exe" | "svchost.exe" | "rpcss.exe"
            | "lsass.exe" | "conhost.exe",
        ) => true,
        // Without this, it's a window for looking at files.
        Some("explorer.exe") => item(1) == "/desktop",
        _ => false,
    }
}

/// Changes only if the folder is replaced, not when its contents change.
fn folder_id(path: &Path) -> Option<String> {
    let folder = fs::metadata(path).ok()?;
    Some(format!(
        "{path:?} {} {} {}.{}\n",
        volume_id(path)?,
        folder.ino(),
        folder.st_birthtime(),
        folder.st_birthtime_nsec()
    ))
}

fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    let _ = fs::remove_file(path);
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?
        .write_all(data)
}

fn listen_for_stop() {
    for number in [SIGHUP, SIGINT, SIGTERM] {
        // SAFETY: the handler only sets an atomic value, which is allowed.
        unsafe { signal(number, stop_requested) };
    }
}

/// Another program's environment, if it's this user's.
pub fn environment(pid: c_int) -> Vec<Vec<u8>> {
    let (arguments, mut details) = process_details(pid);
    details.split_off(arguments.min(details.len()))
}

/// Another program's arguments, then its environment, if it's this user's. The
/// number is how many arguments it started with. Wine can take some away
/// later, and then the first variables are counted as arguments.
fn process_details(pid: c_int) -> (usize, Vec<Vec<u8>>) {
    const CTL_KERN: c_int = 1;
    const KERN_PROCARGS2: c_int = 49;
    let name = [CTL_KERN, KERN_PROCARGS2, pid];
    let mut data = vec![0u8; 256 * 1024];
    let mut length = data.len();
    // SAFETY: the buffer and its length match, and nothing new is set.
    let result = unsafe {
        sysctl(
            name.as_ptr(),
            3,
            data.as_mut_ptr(),
            &mut length,
            std::ptr::null(),
            0,
        )
    };
    if result != 0 || length < 4 {
        return (0, Vec::new());
    }
    data.truncate(length);
    // The number of arguments, the program's path, then the arguments and the
    // environment, each ending with a NUL. The path can have extra NULs after it.
    let count = i32::from_ne_bytes([data[0], data[1], data[2], data[3]]).max(0) as usize;
    let mut items = data[4..].split(|&byte| byte == 0);
    let _path = items.next();
    let mut items = items.skip_while(|item| item.is_empty());
    let mut details: Vec<_> = items.by_ref().take(count).map(<[u8]>::to_vec).collect();
    details.extend(items.filter(|item| !item.is_empty()).map(<[u8]>::to_vec));
    (count, details)
}

fn check(child: &mut Child) -> Result<Option<ExitStatus>> {
    child
        .try_wait()
        .map_err(|error| format!("Could not wait for the game: {error}"))
}

/// Shells use 128 plus the signal's number.
fn exit_code(status: ExitStatus) -> i32 {
    status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .unwrap_or(1)
}

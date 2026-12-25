//! These tests use temporary folders, never the real Steam or program folder.
//! They replace `open` and `pgrep` with scripts, so they can't open, close or
//! change any real apps. They never run the real program. The installer's
//! tests replace its download, so they never use the internet.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{self, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;
use std::{env, fs, thread};

use just_on_mac::launcher::{
    Launch, block_loader_links, drew_after, ended_well, environment, parse, shows_crash,
    tool_folder, vsync_value,
};
use just_on_mac::*;

const TOOL: &str = "bridgeplay-proton-winecx-11.17";
const FORCE_WINDOWS: &str = "@sSteamCmdForcePlatformType windows\n";

/// Records what it's asked to open. Closes the fake Steam, and acts like
/// Bridgeplay's setup commands. Their arguments are:
/// -W -n -g --stdout <5> --stderr <7> <app> --args <10>
const FAKE_OPEN: &str = r#"
cd "$(dirname "$0")"
echo "$*" >> opened
case "$*" in
*steam://exit) rm -f steam-is-open ;;
*"--install-into-steam --unattended")
    if [ -e needs-permission ]; then
        rm needs-permission
        echo "Allow your terminal app in Settings > App Management." >> "$7"
    elif [ -e cannot-open ]; then
        echo "The application cannot be opened." >&2
        exit 1
    elif [ -e install-fails ]; then
        echo "The disk is full." >> "$7"
    else
        # The last character of the first line is cut off.
        printf 'Downloading \302\nBridgeplay 0.7.71 (88) installed into Steam.\n' >> "$5"
    fi ;;
*--setup-winecx)
    [ -e no-graphics ] || echo "Game Porting Toolkit linked from here." >> "$5"
    touch Steam.app/Contents/MacOS/notproton.dylib
    echo "WineCX is set up." >> "$5" ;;
esac
"#;

/// A temporary home folder that also holds a fake project. Deleted when dropped.
struct FakeMac {
    home: PathBuf,
    paths: Paths,
}

impl FakeMac {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let home = env::temp_dir().join(format!("just-on-mac-test-{}-{id}", process::id()));
        let paths = Paths {
            apple_silicon: true,
            macos: "26.0".into(),
            steam_dir: home.join("Library/Application Support/Steam"),
            steam_app: home.join("Steam.app"),
            shortcut: home.join("Applications/Just Cause 3.app"),
            bridgeplay_data: home.join("Library/Application Support/bridgeplay"),
            program_dir: home.join("program"),
            open: home.join("open"),
            pgrep: home.join("pgrep"),
            codesign: home.join("codesign"),
            rosetta: home.join("rosetta"),
            window: None,
        };
        fs::create_dir_all(&paths.steam_dir).unwrap();
        fs::create_dir_all(&paths.program_dir).unwrap();
        write(&paths.rosetta, "");
        write_script(&paths.open, FAKE_OPEN);
        write_script(&paths.pgrep, r#"[ -e "$(dirname "$0")/steam-is-open" ]"#);
        write_script(
            &paths.codesign,
            r#"[ ! -e "$(dirname "$0")/broken-signature" ]"#,
        );
        Self { home, paths }
    }

    /// Everything the program has opened, one per line.
    fn opened(&self) -> String {
        fs::read_to_string(self.home.join("opened")).unwrap_or_default()
    }

    /// Turns on one of the situations that `FAKE_OPEN` and `pgrep` look for.
    fn turn_on(&self, name: &str) {
        write(&self.home.join(name), "");
    }

    fn steam(&self) -> &Path {
        &self.paths.steam_dir
    }

    fn dev_cfg(&self) -> PathBuf {
        let client = "Steam.AppBundle/Steam/Contents/MacOS";
        self.steam().join(client).join("steam_dev.cfg")
    }

    fn list_libraries(&self, libraries: &[&Path]) {
        let folders: String = libraries
            .iter()
            .map(|path| format!("\"0\" {{ \"path\" \"{}\" }}\n", path.display()))
            .collect();
        write(
            &self.steam().join("steamapps/libraryfolders.vdf"),
            &format!("\"libraryfolders\" {{ {folders} }}"),
        );
    }

    fn set_up_bridgeplay(&self) {
        let contents = self.paths.steam_app.join("Contents");
        write(&self.dylib(), "");
        self.load_into_steam(&self.dylib());
        write(&contents.join("MacOS/steam_osx"), "");
        self.install_tool(TOOL);
        self.set_tools(&[("0", TOOL)]);
    }

    /// Sets the library that Steam loads when it opens.
    fn load_into_steam(&self, library: &Path) {
        let plist = format!(
            r#"<?xml version="1.0"?><plist version="1.0"><dict><key>LSEnvironment</key><dict>
            <key>DYLD_INSERT_LIBRARIES</key><string>{}</string></dict></dict></plist>"#,
            library.display()
        );
        write(&self.paths.steam_app.join("Contents/Info.plist"), &plist);
    }

    fn install_tool(&self, tool: &str) {
        for file in self.tool_files(tool) {
            write(&file, "");
        }
    }

    /// Every file a tool needs.
    fn tool_files(&self, tool: &str) -> [PathBuf; 5] {
        let steam_tool = self.steam().join("compatibilitytools.d").join(tool);
        let build = tool.strip_prefix("bridgeplay-proton-").unwrap();
        let wine = self
            .paths
            .bridgeplay_data
            .join(format!("runners/crossover-{build}/CrossOver/lib"));
        [
            steam_tool.join("run"),
            wine.join("notproton-backends/d3dmetal.enabled"),
            wine.join("external/D3DMetal.framework/D3DMetal"),
            wine.join("external/libd3dshared.dylib"),
            wine.join("wine/x86_64-windows/d3d11.dll"),
        ]
    }

    /// Sets Steam's tools, as pairs of game IDs and tool names.
    fn set_tools(&self, tools: &[(&str, &str)]) {
        let tools: String = tools
            .iter()
            .map(|(id, tool)| format!(r#""{id}" {{ "name" "{tool}" "priority" "75" }} "#))
            .collect();
        write(
            &self.steam().join("config/config.vdf"),
            &format!(
                r#""InstallConfigStore" {{ "Software" {{ "Valve" {{ "Steam" {{
                "CompatToolMapping" {{ {tools} }} }} }} }} }}"#
            ),
        );
    }

    /// Everything saved in the program folder, except the lock file.
    fn saved(&self) -> Vec<String> {
        let files = fs::read_dir(&self.paths.program_dir).unwrap();
        files
            .map(|file| file.unwrap().file_name().into_string().unwrap())
            .filter(|name| name != ".lock")
            .collect()
    }

    /// Where Bridgeplay looks for Apple's graphics.
    fn graphics(&self) -> PathBuf {
        let data = &self.paths.bridgeplay_data;
        data.join("gptk/external/D3DMetal.framework")
    }

    fn dylib(&self) -> PathBuf {
        self.paths.steam_app.join("Contents/MacOS/notproton.dylib")
    }
}

impl Drop for FakeMac {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.home);
    }
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn write_script(path: &Path, script: &str) {
    write(path, &format!("#!/bin/sh\n{script}\n"));
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn approval_is_not_needed(_: &str) -> Result<()> {
    panic!("asked for approval")
}

fn manifest(library: &Path) -> PathBuf {
    library.join("steamapps/appmanifest_225540.acf")
}

fn game_dir(library: &Path) -> PathBuf {
    library.join("steamapps/common/Just Cause 3")
}

fn write_manifest(library: &Path, flags: u32, build_id: &str) {
    write(
        &manifest(library),
        &format!(
            r#""AppState" {{ "appid" "225540" "StateFlags" "{flags}"
            "installdir" "Just Cause 3" "buildid" "{build_id}" }}"#
        ),
    );
}

fn install_game(library: &Path) {
    write_manifest(library, 4, "20206564");
    write(&game_dir(library).join("JustCause3.exe"), "");
}

#[track_caller]
fn assert_error<T: std::fmt::Debug>(result: Result<T>, expected: &str) {
    let error = result.unwrap_err();
    assert!(error.contains(expected), "{error}");
}

// ---- Checking the Mac ----

#[test]
fn supports_only_macs_that_bridgeplay_supports() {
    let mut mac = FakeMac::new();
    for (apple_silicon, macos, expected) in [
        (true, "26", None),
        (true, "26.6.2", None),
        (true, "27.1", None),
        (true, "100.0", None),
        (true, "25.9", Some("This Mac has macOS 25.9.")),
        (true, "15.7.1", Some("This Mac has macOS 15.7.1.")),
        (true, "12.0", Some("This Mac has macOS 12.0.")),
        (false, "15.7.1", Some("This Mac has an Intel processor.")),
        (false, "26.6.2", Some("This Mac has an Intel processor.")),
        (true, "", Some("Could not understand the macOS version")),
        (true, "new", Some("Could not understand the macOS version")),
    ] {
        mac.paths.apple_silicon = apple_silicon;
        mac.paths.macos = macos.into();
        match expected {
            None => check_mac(&mac.paths).unwrap(),
            Some(expected) => assert_error(check_mac(&mac.paths), expected),
        }
    }
}

#[test]
fn changes_nothing_on_an_unsupported_mac() {
    for (apple_silicon, macos) in [(false, "26.6.2"), (true, "15.7.1")] {
        let mut mac = FakeMac::new();
        install_game(mac.steam());
        fs::create_dir_all(&mac.paths.steam_app).unwrap();
        write(&mac.dev_cfg(), FORCE_WINDOWS);
        mac.turn_on("steam-is-open");
        fs::remove_dir(&mac.paths.program_dir).unwrap();
        mac.paths.apple_silicon = apple_silicon;
        mac.paths.macos = macos.into();

        let result = install(&mac.paths, approval_is_not_needed);
        assert_error(result, "Nothing was changed.");
        assert_eq!(mac.opened(), "");
        assert!(mac.dev_cfg().exists());
        // It doesn't even create its own folder.
        assert!(!mac.paths.program_dir.exists());
    }
}

// ---- Finding the game ----

#[test]
fn finds_the_game_and_its_version() {
    let mac = FakeMac::new();
    install_game(mac.steam());

    let game = find_game(mac.steam()).unwrap();
    assert_eq!(game.install_dir, game_dir(mac.steam()));
    assert_eq!(game.build_id, "20206564");
}

#[test]
fn finds_a_ready_copy_despite_problems_in_other_libraries() {
    let mac = FakeMac::new();
    let other = mac.home.join("Other Drive");
    let unplugged = mac.home.join("Unplugged Drive");
    mac.list_libraries(&[mac.steam(), &unplugged, &other]);
    write_manifest(mac.steam(), 1042, "0");
    install_game(&other);

    let game = find_game(mac.steam()).unwrap();
    assert_eq!(game.install_dir, game_dir(&other));
}

#[test]
fn accepts_only_finished_installs() {
    let mac = FakeMac::new();
    install_game(mac.steam());

    // Installed, alone or with an optional update or the game running.
    for flags in [4, 4 | 16, 4 | 64] {
        write_manifest(mac.steam(), flags, "20206564");
        assert!(find_game(mac.steam()).is_ok(), "flags {flags}");
    }

    // 1042 is what Steam saved during a real first download. The rest are not
    // installed, need an update, have a problem, or include an unknown flag.
    for flags in [
        0,
        2,
        16,
        1042,
        4 | 2,
        4 | 32,
        4 | 128,
        4 | 1024,
        4 | 1 << 30,
    ] {
        write_manifest(mac.steam(), flags, "20206564");
        assert_error(find_game(mac.steam()), "is not ready");
    }

    write_manifest(mac.steam(), 4, "0");
    assert_error(find_game(mac.steam()), "is not ready");
}

#[test]
fn explains_what_is_missing() {
    let mac = FakeMac::new();
    assert_error(find_game(&mac.home.join("None")), "Steam's folder");
    assert_error(find_game(mac.steam()), "was not found in Steam");

    write_manifest(mac.steam(), 4, "20206564");
    assert_error(find_game(mac.steam()), "JustCause3.exe is missing");
}

#[test]
fn says_which_steam_file_is_damaged() {
    let mac = FakeMac::new();
    for text in [
        "",
        r#""AppState" {"#,
        r#""AppState" { }"#,
        r#""AppState" { "StateFlags" "abc" "buildid" "1" }"#,
    ] {
        write(&manifest(mac.steam()), text);
        assert_error(find_game(mac.steam()), "appmanifest_225540.acf");
    }
}

#[test]
fn reads_steam_files() {
    let file = parse_vdf(r#""Root" { "Path" "/My \"Games\" {1}\\é" "Empty" { } }"#).unwrap();
    let root = file.get("root").unwrap();
    assert_eq!(root.text("path"), Some(r#"/My "Games" {1}\é"#));
    assert_eq!(root.text("empty"), None);
    assert_eq!(root.text("missing"), None);

    for text in [
        r#""a" {"#,
        r#""a" { "b" }"#,
        r#""a""#,
        r#""a" "b"#,
        r#""a" "b\"#,
        "}",
        "abc",
    ] {
        assert!(parse_vdf(text).is_err(), "{text:?}");
    }
}

#[test]
fn rejects_unsafe_names_from_steam() {
    let mac = FakeMac::new();
    install_game(mac.steam());
    for (folder, build) in [
        ("../Other", "1"),
        ("/Other", "1"),
        ("a/b", "1"),
        ("..", "1"),
        ("Just Cause 3", "1/../2"),
    ] {
        let text = format!(
            r#""AppState" {{ "StateFlags" "4" "installdir" "{folder}" "buildid" "{build}" }}"#
        );
        write(&manifest(mac.steam()), &text);
        assert_error(find_game(mac.steam()), "appmanifest_225540.acf");
    }
}

#[test]
fn backs_up_the_game_once_and_replaces_partial_backups() {
    let mac = FakeMac::new();
    install_game(mac.steam());
    let game = find_game(mac.steam()).unwrap();
    write(&mac.paths.backups().join("game-partial/old"), "");
    back_up_game(&game, &mac.paths).unwrap();

    let backup = mac.paths.backups().join("game-20206564");
    let exe = backup.join("Just Cause 3/JustCause3.exe");
    assert!(exe.is_file());
    assert!(backup.join("appmanifest_225540.acf").is_file());
    assert!(!backup.join("old").exists());
    assert!(!mac.paths.backups().join("game-partial").exists());

    // Later changes to the game don't affect the backup.
    write(&game.install_dir.join("JustCause3.exe"), "changed");
    back_up_game(&game, &mac.paths).unwrap();
    assert_eq!(fs::read_to_string(exe).unwrap(), "");
}

// ---- Bridgeplay ----

#[test]
fn bridgeplay_needs_every_part_to_be_set_up() {
    let mac = FakeMac::new();
    assert!(!bridgeplay_is_set_up(&mac.paths));
    mac.set_up_bridgeplay();
    assert!(bridgeplay_is_set_up(&mac.paths));

    for file in mac.tool_files(TOOL).iter().chain([&mac.dylib()]) {
        // The framework is a folder, so remove all of it.
        if file.ends_with("D3DMetal") {
            fs::remove_dir_all(file.parent().unwrap()).unwrap();
        } else {
            fs::remove_file(file).unwrap();
        }
        assert!(!bridgeplay_is_set_up(&mac.paths), "{}", file.display());
        mac.set_up_bridgeplay();
        assert!(bridgeplay_is_set_up(&mac.paths));
    }

    // A Steam update can put back Valve's Info.plist.
    let plist = mac.paths.steam_app.join("Contents/Info.plist");
    write(&plist, "<plist version=\"1.0\"><dict></dict></plist>");
    assert!(!bridgeplay_is_set_up(&mac.paths));
    mac.load_into_steam(Path::new("/elsewhere/notproton.dylib"));
    assert!(!bridgeplay_is_set_up(&mac.paths));

    // An interrupted repair can leave only Steam's signature broken.
    mac.set_up_bridgeplay();
    mac.turn_on("broken-signature");
    assert!(!bridgeplay_is_set_up(&mac.paths));
    fs::remove_file(mac.home.join("broken-signature")).unwrap();

    // The config file may still be being written.
    write(
        &mac.steam().join("config/config.vdf"),
        "\"InstallConfigStore\" {",
    );
    assert!(!bridgeplay_is_set_up(&mac.paths));
}

#[test]
fn bridgeplay_checks_the_tool_this_game_uses() {
    let mac = FakeMac::new();
    mac.set_up_bridgeplay();
    for tool in ["another-tool", "bridgeplay-proton-missing"] {
        mac.set_tools(&[("0", tool)]);
        assert!(!bridgeplay_is_set_up(&mac.paths));
        mac.set_tools(&[("0", TOOL), ("225540", tool)]);
        assert!(!bridgeplay_is_set_up(&mac.paths));
    }

    // Other games' tools don't matter, and neither does an empty one.
    mac.set_tools(&[("0", TOOL), ("1", "another-tool"), ("225540", "")]);
    assert!(bridgeplay_is_set_up(&mac.paths));

    // A different tool is fine if it's ready.
    let other = "bridgeplay-proton-other";
    mac.install_tool(other);
    mac.set_tools(&[("0", TOOL), ("225540", other)]);
    assert!(bridgeplay_is_set_up(&mac.paths));
}

#[test]
fn bridgeplay_needs_working_links_to_the_graphics() {
    let mac = FakeMac::new();
    mac.set_up_bridgeplay();
    let library = &mac.tool_files(TOOL)[3];
    fs::remove_file(library).unwrap();
    let target = mac.home.join("graphics.dylib");
    symlink(&target, library).unwrap();
    assert!(!bridgeplay_is_set_up(&mac.paths));
    write(&target, "");
    assert!(bridgeplay_is_set_up(&mac.paths));
}

#[test]
fn refuses_apps_not_signed_by_bridgeplay() {
    let mac = FakeMac::new();
    let fake = mac.paths.bridgeplay_app();
    write(&fake.join("Contents/MacOS/Bridgeplay"), "");
    assert_error(check_signature(&fake), "security check");

    // Validly signed, but by Apple.
    let calculator = Path::new("/System/Applications/Calculator.app");
    assert!(calculator.exists());
    assert_error(check_signature(calculator), "security check");
}

/// Downloads the real Bridgeplay to a temporary folder. Never opens it.
#[test]
#[ignore = "downloads 31 MB; run with: tools/check.sh --ignored"]
fn downloads_and_checks_the_real_bridgeplay() {
    let mac = FakeMac::new();
    let app = mac.paths.bridgeplay_app();
    install_bridgeplay(&mac.paths).unwrap();
    check_signature(&app).unwrap();

    // Only the app is left behind, and everything stayed in program/libs.
    let libs = fs::read_dir(mac.paths.program_dir.join("libs")).unwrap();
    let names: Vec<_> = libs.map(|entry| entry.unwrap().file_name()).collect();
    assert_eq!(names, ["Bridgeplay.app"]);

    // Any change to the app must fail the check.
    write(&app.join("Contents/Resources/extra"), "");
    assert_error(check_signature(&app), "security check");
}

#[test]
fn rejects_graphics_without_a_valid_signature() {
    let signature =
        "c1KzWSGuEeCXxar08KbnjbxfFkDx9WlQQujQdOllMxXSDi23VqWdaFnmfA/O8AcQcAuU/KznKxK9pG0H94Z7DQ==";
    for text in [
        "".into(),
        "x".into(),
        signature.to_owned(),
        "not-base64! 4".into(),
        "AAAA 4".into(),
        format!("{signature} 5"),
        format!("{signature} 4"),
    ] {
        assert_error(check_download(b"fake", &text), "damaged");
    }
}

#[test]
fn leaves_an_existing_graphics_folder_alone() {
    let mac = FakeMac::new();
    write(&mac.paths.bridgeplay_data.join("gptk/file"), "");
    install_graphics(&mac.paths).unwrap();
    assert!(mac.saved().is_empty());
    assert!(mac.paths.bridgeplay_data.join("gptk/file").exists());
}

#[test]
fn refuses_unsigned_graphics() {
    let mac = FakeMac::new();
    let graphics = mac.paths.program_dir.join("libs/gptk");
    write(&graphics.join("License.rtf"), "");
    write(&graphics.join("external/D3DMetal.framework/D3DMetal"), "");
    assert_error(install_graphics(&mac.paths), "security check");
    assert!(!mac.paths.bridgeplay_data.exists());
}

/// Downloads the real graphics to a temporary folder. Never uses them.
#[test]
#[ignore = "downloads 47 MB; run with: tools/check.sh --ignored"]
fn downloads_checks_and_links_the_real_graphics() {
    let mac = FakeMac::new();
    let graphics = mac.paths.program_dir.join("libs/gptk");
    let link = mac.paths.bridgeplay_data.join("gptk");
    install_graphics(&mac.paths).unwrap();
    assert_eq!(fs::read_link(&link).unwrap(), graphics);
    assert!(mac.graphics().is_dir());

    // A link to the project's old location is fixed without downloading again.
    fs::remove_file(&link).unwrap();
    symlink(mac.home.join("old location"), &link).unwrap();
    install_graphics(&mac.paths).unwrap();
    assert!(mac.graphics().is_dir());

    // Any change to Apple's files must fail the check.
    write(&mac.graphics().join("Versions/A/Resources/LICENSE"), "");
    assert_error(install_graphics(&mac.paths), "security check");
}

#[test]
fn sets_up_bridgeplay_after_waiting_for_permission() {
    let mac = FakeMac::new();
    mac.set_up_bridgeplay();
    fs::remove_file(mac.dylib()).unwrap();
    mac.turn_on("needs-permission");

    set_up_bridgeplay(&mac.paths).unwrap();

    let opened = mac.opened();
    let opened: Vec<_> = opened.lines().collect();
    assert_eq!(opened.len(), 4, "{opened:?}");
    let install = "Bridgeplay.app --args --install-into-steam --unattended";
    assert!(opened[0].ends_with(install));
    assert!(opened[1].ends_with("?Privacy_AppBundles"));
    assert!(opened[2].ends_with(install));
    assert!(opened[3].ends_with("--setup-winecx"));
}

#[test]
fn reports_bridgeplay_errors_and_stops() {
    for (problem, message) in [
        ("install-fails", "The disk is full."),
        ("cannot-open", "The application cannot be opened."),
    ] {
        let mac = FakeMac::new();
        mac.turn_on(problem);
        assert_error(set_up_bridgeplay(&mac.paths), message);
        assert!(!mac.opened().contains("--setup-winecx"));
    }
}

#[test]
fn checks_that_bridgeplay_really_finished() {
    // It says it worked, but the rest of its setup is missing.
    let mac = FakeMac::new();
    fs::create_dir_all(mac.dylib().parent().unwrap()).unwrap();
    assert_error(set_up_bridgeplay(&mac.paths), "still missing");

    // It isn't using Apple's graphics.
    let mac = FakeMac::new();
    mac.set_up_bridgeplay();
    mac.turn_on("no-graphics");
    assert_error(set_up_bridgeplay(&mac.paths), "Apple's graphics");
}

// ---- Steam's settings and the shortcut ----

#[test]
fn closes_steam_only_if_it_is_open() {
    let mac = FakeMac::new();
    quit_steam(&mac.paths).unwrap();
    assert_eq!(mac.opened(), "");

    mac.turn_on("steam-is-open");
    quit_steam(&mac.paths).unwrap();
    assert_eq!(mac.opened(), "-g steam://exit\n");

    // It must only look for this account's Steam.
    write_script(
        &mac.paths.pgrep,
        r#"[ "$1 $2 $4" = "-x -U steam_osx" ] && exit 1; exit 2"#,
    );
    quit_steam(&mac.paths).unwrap();
    write_script(&mac.paths.pgrep, "exit 2");
    assert_error(quit_steam(&mac.paths), "Could not check");
}

#[test]
fn removes_only_the_windows_setting_and_keeps_the_first_backup() {
    let mac = FakeMac::new();
    let backup = mac.paths.program_dir.join("backups/steam_dev.cfg");
    stop_forcing_windows(&mac.paths).unwrap();
    assert!(mac.saved().is_empty());

    let original = format!("@first 1\n{FORCE_WINDOWS}@last 2");
    write(&mac.dev_cfg(), &original);
    stop_forcing_windows(&mac.paths).unwrap();
    let changed = fs::read_to_string(mac.dev_cfg()).unwrap();
    assert_eq!(changed, "@first 1\n@last 2");
    assert_eq!(fs::read_to_string(&backup).unwrap(), original);

    // With nothing else in it, the file is removed.
    write(&mac.dev_cfg(), FORCE_WINDOWS);
    stop_forcing_windows(&mac.paths).unwrap();
    assert!(!mac.dev_cfg().exists());
    assert_eq!(fs::read_to_string(&backup).unwrap(), original);

    // No temporary files are left behind.
    let saved = fs::read_dir(mac.paths.backups()).unwrap().count();
    let steam = fs::read_dir(mac.dev_cfg().parent().unwrap());
    assert_eq!((saved, steam.unwrap().count()), (1, 0));
}

#[test]
fn leaves_the_windows_setting_alone_if_it_cannot_be_backed_up() {
    let mac = FakeMac::new();
    write(&mac.dev_cfg(), FORCE_WINDOWS);
    write(&mac.paths.backups(), "a file where the folder should go");

    assert_error(stop_forcing_windows(&mac.paths), "Could not save");
    assert_eq!(fs::read_to_string(mac.dev_cfg()).unwrap(), FORCE_WINDOWS);
}

#[test]
fn recognises_the_steam_shortcut() {
    let mac = FakeMac::new();
    let shortcut = &mac.paths.shortcut;
    let script = shortcut.join("Contents/MacOS/run.sh");
    assert!(!shortcut_opens_game(shortcut));

    write(&script, "#!/bin/bash\n\nopen steam://run/225540\n");
    assert!(shortcut_opens_game(shortcut));

    write(&script, "#!/bin/bash\n\nopen steam://run/2255401\n");
    assert!(!shortcut_opens_game(shortcut));
}

// ---- Whole setup ----

#[test]
fn starts_the_game_in_the_steam_bridgeplay_changed() {
    let mac = FakeMac::new();
    start_game(&mac.paths).unwrap();
    let steam = mac.paths.steam_app.display();
    assert_eq!(mac.opened(), format!("-a {steam} steam://run/225540\n"));

    write_script(&mac.paths.open, "echo 'No Steam' >&2; exit 1");
    assert_error(start_game(&mac.paths), "No Steam");

    // Steam must stay closed while another copy changes it.
    let _other = lock(&mac.paths).unwrap();
    assert_error(start_game(&mac.paths), "already running");
}

#[test]
fn warns_about_low_power_mode_only_when_it_is_on() {
    for (settings, warns) in [
        ("Currently in use:\n powermode            1\n sleep 1", true),
        (" lowpowermode         1", true),
        (" powermode            0", false),
        (" powermode            2", false),
        (" lowpowermode         0\n hibernatemode 1", false),
        (" highpowermode        1", false),
        ("", false),
    ] {
        let message = ready_message(settings);
        assert!(message.starts_with("To play, open Steam"));
        assert_eq!(message.contains("Low Power Mode"), warns, "{settings:?}");
    }
}

#[test]
fn opens_and_changes_nothing_when_everything_is_set_up() {
    let mac = FakeMac::new();
    install_game(mac.steam());
    mac.set_up_bridgeplay();
    set_up_launcher(&mac.paths).unwrap();
    mac.turn_on("steam-is-open");

    install(&mac.paths, approval_is_not_needed).unwrap();
    assert_eq!(mac.opened(), "");
    assert!(mac.saved().is_empty());
}

#[test]
fn lets_steam_update_the_game_once_everything_is_set_up() {
    let mac = FakeMac::new();
    mac.set_up_bridgeplay();
    set_up_launcher(&mac.paths).unwrap();
    write_manifest(mac.steam(), 4 | 2, "20206564");

    install(&mac.paths, approval_is_not_needed).unwrap();
    assert_eq!(mac.opened(), "");
}

#[test]
fn can_repair_bridgeplay_when_the_game_looks_unfinished() {
    let mac = FakeMac::new();
    write_manifest(mac.steam(), 4 | 2, "20206564");
    mac.set_up_bridgeplay();
    // A Steam update removed Bridgeplay.
    fs::remove_file(mac.dylib()).unwrap();

    // It gets as far as asking, instead of stopping at the game.
    assert_error(install(&mac.paths, |_| Err("Asked".into())), "Asked");

    // With the Windows setting, the game must be ready.
    write(&mac.dev_cfg(), FORCE_WINDOWS);
    assert_error(install(&mac.paths, approval_is_not_needed), "is not ready");
    assert_eq!(mac.opened(), "");
}

#[test]
fn changes_nothing_if_the_game_is_not_ready() {
    let mac = FakeMac::new();
    write_manifest(mac.steam(), 1042, "0");
    fs::create_dir_all(&mac.paths.steam_app).unwrap();
    write(&mac.dev_cfg(), FORCE_WINDOWS);

    assert_error(install(&mac.paths, approval_is_not_needed), "is not ready");
    assert_eq!(mac.opened(), "");
    assert!(mac.dev_cfg().exists());
    assert!(mac.saved().is_empty());
}

#[test]
fn changes_nothing_if_the_game_uses_a_tool_that_is_not_ready() {
    let mac = FakeMac::new();
    install_game(mac.steam());
    mac.set_up_bridgeplay();
    write(&mac.dev_cfg(), FORCE_WINDOWS);
    mac.set_tools(&[("0", TOOL), ("225540", "another-tool")]);

    let result = install(&mac.paths, approval_is_not_needed);
    assert_error(result, "with \"another-tool\"");
    assert_eq!(mac.opened(), "");
    assert!(mac.dev_cfg().exists());
}

#[test]
fn changes_nothing_without_approval() {
    let mac = FakeMac::new();
    install_game(mac.steam());
    fs::create_dir_all(&mac.paths.steam_app).unwrap();
    write(&mac.dev_cfg(), FORCE_WINDOWS);
    mac.turn_on("steam-is-open");

    assert_error(install(&mac.paths, |_| Err("No".into())), "No");
    assert_eq!(mac.opened(), "");
    assert!(mac.dev_cfg().exists());
    assert!(mac.saved().is_empty());
}

#[test]
fn only_y_counts_as_approval() {
    for answer in ["y\n", "Y\n", " y \n"] {
        ask_for_approval("", true, &mut answer.as_bytes()).unwrap();
    }
    for answer in ["", "\n", "n\n", "yes please\n", "no\ny\n"] {
        let result = ask_for_approval("", true, &mut answer.as_bytes());
        assert_error(result, "nothing was changed");
    }
    // Nothing can approve it automatically.
    let result = ask_for_approval("", false, &mut "y\n".as_bytes());
    assert_error(result, "needs your approval");
}

#[test]
fn closes_steam_and_backs_up_the_game_before_changing_the_setting() {
    let mac = FakeMac::new();
    install_game(mac.steam());
    mac.set_up_bridgeplay();
    write(&mac.dev_cfg(), FORCE_WINDOWS);
    mac.turn_on("steam-is-open");

    install(&mac.paths, |_| Ok(())).unwrap();
    // It leaves starting Steam and the game to the user.
    assert_eq!(mac.opened(), "-g steam://exit\n");
    assert!(mac.paths.backups().join("game-20206564").is_dir());
    assert!(!mac.dev_cfg().exists());

    install(&mac.paths, approval_is_not_needed).unwrap();
}

#[test]
fn keeps_the_windows_setting_if_the_game_cannot_be_backed_up() {
    let mac = FakeMac::new();
    install_game(mac.steam());
    mac.set_up_bridgeplay();
    write(&mac.dev_cfg(), FORCE_WINDOWS);
    write(&mac.paths.backups(), "a file where the folder should go");

    assert_error(install(&mac.paths, |_| Ok(())), "Could not back up");
    assert!(mac.dev_cfg().exists());
    assert_eq!(mac.opened(), "");
}

#[test]
fn keeps_the_windows_setting_if_steam_opens_again() {
    let mac = FakeMac::new();
    install_game(mac.steam());
    mac.set_up_bridgeplay();
    write(&mac.dev_cfg(), FORCE_WINDOWS);
    // Steam is closed when first checked, then open when checked again.
    write_script(
        &mac.paths.pgrep,
        r#"cd "$(dirname "$0")"; [ -e checked ] || { touch checked; exit 1; }"#,
    );

    assert_error(install(&mac.paths, |_| Ok(())), "opened during setup");
    assert!(mac.dev_cfg().exists());
    assert_eq!(mac.opened(), "");
}

#[test]
fn only_one_copy_can_run_at_a_time() {
    let mac = FakeMac::new();
    install_game(mac.steam());
    mac.set_up_bridgeplay();

    // This applies even when there's nothing to set up.
    let other = lock(&mac.paths).unwrap();
    assert_error(
        install(&mac.paths, approval_is_not_needed),
        "already running",
    );
    assert_eq!(mac.opened(), "");
    drop(other);

    // The first copy keeps its lock while it waits for approval.
    write(&mac.dev_cfg(), FORCE_WINDOWS);
    let result = install(&mac.paths, |_| lock(&mac.paths).map(|_| ()));
    assert_error(result, "already running");
    assert!(mac.dev_cfg().exists());
}

#[test]
fn releases_the_lock_even_while_other_programs_are_starting() {
    // A program that's starting can briefly share the open lock file.
    let mac = FakeMac::new();
    let stop = AtomicBool::new(false);
    let still_locked = thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    let _ = Command::new("/usr/bin/true").output();
                }
            });
        }
        let failures = (0..5000).filter(|_| lock(&mac.paths).is_err()).count();
        stop.store(true, Ordering::Relaxed);
        failures
    });
    assert_eq!(still_locked, 0);
}

#[test]
fn refuses_to_open_a_fake_bridgeplay_or_change_steam() {
    let mac = FakeMac::new();
    install_game(mac.steam());
    fs::create_dir_all(&mac.paths.steam_app).unwrap();
    let fake = mac.paths.bridgeplay_app();
    write(&fake.join("Contents/MacOS/Bridgeplay"), "");
    write(&mac.dev_cfg(), FORCE_WINDOWS);
    mac.turn_on("steam-is-open");

    assert_error(install(&mac.paths, |_| Ok(())), "security check");
    assert_eq!(mac.opened(), "");
    assert!(mac.dev_cfg().exists());
}

// ---- The faster launcher ----

fn config(mac: &FakeMac) -> PathBuf {
    mac.steam().join("config/config.vdf")
}

#[test]
fn adds_only_the_launcher_to_steams_settings() {
    let mac = FakeMac::new();
    mac.set_up_bridgeplay();
    let before = fs::read_to_string(config(&mac)).unwrap();
    let after = with_launcher(&before).unwrap();
    assert!(after.contains(LAUNCHER_TOOL));

    // Without the new entry, every byte is the same.
    let start = after.find("\n\t\t\t\t\t\"225540\"").unwrap();
    let end = start + after[start..].find('}').unwrap() + 1;
    assert_eq!(format!("{}{}", &after[..start], &after[end..]), before);

    assert_error(with_launcher(&after), "already has a tool");
    assert_error(with_launcher("\"InstallConfigStore\" {"), "");
    assert_error(with_launcher("\"InstallConfigStore\" { }"), "is missing");
}

#[test]
fn sets_up_the_launcher_and_replaces_old_versions() {
    let mac = FakeMac::new();
    install_game(mac.steam());
    mac.set_up_bridgeplay();
    fs::set_permissions(config(&mac), fs::Permissions::from_mode(0o600)).unwrap();
    assert!(!launcher_is_set_up(&mac.paths));

    mac.turn_on("steam-is-open");
    assert_error(set_up_launcher(&mac.paths), "Steam was opened");
    install(&mac.paths, |changes| {
        assert!(changes.contains("faster launcher"));
        Ok(())
    })
    .unwrap();
    assert!(launcher_is_set_up(&mac.paths));
    assert!(bridgeplay_is_set_up(&mac.paths));
    // The settings can include sign-in details, so they must stay private,
    // and there must be no copies.
    let mode = fs::metadata(config(&mac)).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    assert_eq!(
        fs::read_dir(config(&mac).parent().unwrap())
            .unwrap()
            .count(),
        1
    );

    let folder = mac.steam().join("compatibilitytools.d").join(LAUNCHER_TOOL);
    write(&folder.join("version"), "0.0.1");
    assert!(!launcher_is_set_up(&mac.paths));
    set_up_launcher(&mac.paths).unwrap();
    assert!(launcher_is_set_up(&mac.paths));
}

#[test]
fn never_replaces_a_tool_the_user_chose() {
    let mac = FakeMac::new();
    let other = "bridgeplay-proton-other";
    mac.set_up_bridgeplay();
    mac.install_tool(other);
    // Steam can leave an empty setting.
    for tool in [other, ""] {
        mac.set_tools(&[("0", TOOL), ("225540", tool)]);
        let before = fs::read_to_string(config(&mac)).unwrap();
        assert!(launcher_is_set_up(&mac.paths));
        set_up_launcher(&mac.paths).unwrap();
        assert_eq!(fs::read_to_string(config(&mac)).unwrap(), before);
    }
}

#[test]
fn steam_cloud_needs_proton_in_the_launchers_name() {
    // Without it, Steam can't find the saves, so Steam Cloud stops working.
    assert!(LAUNCHER_TOOL.contains("proton"));
    assert!(!LAUNCHER_TOOL.starts_with("bridgeplay"));

    let folder = Path::new("/tools").join(LAUNCHER_TOOL);
    assert_eq!(tool_folder(&folder.join("run")), Some(folder.clone()));
    assert_eq!(tool_folder(&folder.join("justOnMac")), None);
    assert_eq!(tool_folder(Path::new("/project/run/justOnMac")), None);
}

/// Acts like the end of Bridgeplay's script, and counts how often it runs.
const FAKE_BRIDGEPLAY: &str = r#"
echo "$1" >> "$STEAM_COMPAT_DATA_PATH/runs"
echo "$0" > "$STEAM_COMPAT_DATA_PATH/script"
helper="$STEAM_COMPAT_DATA_PATH/helper"
[ "$1" = run ] && [ -e "$helper" ] && . "$helper"
[ "$1" = run ] && exit "$(cat "$STEAM_COMPAT_DATA_PATH/check-result")"
log=/dev/null
set -- WINEPREFIX="$STEAM_COMPAT_DATA_PATH/pfx" WINESERVER=/usr/bin/true \
  SteamUser=private SteamAppId=225540 LINES="one
two" /usr/bin/true "C:\steam.exe" "$2"
  env -i HOME="$HOME" USER="$USER" LOGNAME="$LOGNAME" SHELL="$SHELL" TMPDIR="$TMPDIR" \
    __CF_USER_TEXT_ENCODING="$__CF_USER_TEXT_ENCODING" "$@" >> "$log" 2>&1 5>&- &
wait
"#;

/// The parts of Wine's files that Bridgeplay checks before every launch.
fn set_up_wine_files(pfx: &Path) {
    let windows = pfx.join("drive_c/windows");
    fs::create_dir_all(pfx.join("drive_c/Program Files (x86)/Steam")).unwrap();
    fs::create_dir_all(pfx.join("dosdevices")).unwrap();
    symlink("../drive_c", pfx.join("dosdevices/c:")).unwrap();
    fs::create_dir_all(pfx.join("drive_c/users/steamuser")).unwrap();
    symlink("steamuser", pfx.join("drive_c/users/crossover")).unwrap();
    for name in ["system.reg", "user.reg", "userdef.reg"] {
        write(&pfx.join(name), "WINE REGISTRY Version 2\n");
    }
    for name in [
        "kernel32", "mspatcha", "ucrtbase", "user32", "version", "win32u", "ws2_32",
    ] {
        for folder in ["system32", "syswow64"] {
            write(&windows.join(format!("{folder}/{name}.dll")), "");
        }
    }
}

/// Saves a command for the next launch, as if Bridgeplay had just used it.
fn save_command(launch: &Launch, command: &str) -> Vec<u8> {
    let key = launch.launch_key().unwrap();
    let saved = [key.as_bytes(), b"\0\0", command.as_bytes()].concat();
    fs::write(launch.tool.join("launch"), &saved).unwrap();
    let data = &launch.env[OsStr::new("STEAM_COMPAT_DATA_PATH")];
    write(
        &Path::new(data).join("bridgeplay-last-launch"),
        "version=1\ncode=ok\n",
    );
    saved
}

fn fake_launch(mac: &FakeMac, args: &[&Path]) -> Launch {
    let data = mac.steam().join("steamapps/compatdata/225540");
    let bridgeplay = mac.steam().join("compatibilitytools.d").join(TOOL);
    let tool = mac.home.join(LAUNCHER_TOOL);
    if !tool.exists() {
        fs::create_dir_all(&tool).unwrap();
        set_up_wine_files(&data.join("pfx"));
        write(&data.join("bridgeplay-last-launch"), "version=1\ncode=ok\n");
        fs::create_dir_all(mac.paths.bridgeplay_data.join("bridge")).unwrap();
        write_script(&bridgeplay.join("run"), FAKE_BRIDGEPLAY);
        write(&bridgeplay.join("build"), "winecx-11.17\n");
        write(&data.join("check-result"), "0");
        write(&mac.steam().join("legacycompat/list.vdf"), "DirectX");
        install_game(mac.steam());
    }
    let mut env = BTreeMap::new();
    let mut set = |name: &str, value: OsString| env.insert(name.into(), value);
    set("PATH", "/usr/bin:/bin".into());
    set("STEAM_COMPAT_APP_ID", "225540".into());
    set("STEAM_COMPAT_DATA_PATH", data.into());
    set("STEAM_COMPAT_CLIENT_INSTALL_PATH", mac.steam().into());
    set("SteamUser", "private".into());
    Launch {
        tool,
        bridgeplay,
        bridgeplay_data: mac.paths.bridgeplay_data.clone(),
        wine_servers: mac.home.join("wine/servers"),
        args: args.iter().map(|arg| arg.into()).collect(),
        env,
    }
}

#[test]
fn skips_only_install_checks_that_passed_and_have_not_changed() {
    let mac = FakeMac::new();
    let check = [
        Path::new("run"),
        Path::new("/legacycompat/iscriptevaluator.exe"),
        Path::new(r"legacycompat\list.vdf"),
    ];
    let launch = fake_launch(&mac, &check);
    let data = mac.steam().join("steamapps/compatdata/225540");
    let runs = || {
        fs::read_to_string(data.join("runs"))
            .unwrap()
            .lines()
            .count()
    };

    // A check that fails has to run again.
    write(&data.join("check-result"), "7");
    assert_eq!(launch.run().unwrap(), 7);
    write(&data.join("check-result"), "0");
    assert_eq!(launch.run().unwrap(), 0);
    assert_eq!(runs(), 2);
    assert_eq!(launch.run().unwrap(), 0);
    assert_eq!(runs(), 2);

    // So does one with something new to install, or with new Wine files.
    write(&mac.steam().join("legacycompat/list.vdf"), "DirectX 2");
    launch.run().unwrap();
    assert_eq!(runs(), 3);
    fs::rename(data.join("pfx"), data.join("old")).unwrap();
    set_up_wine_files(&data.join("pfx"));
    launch.run().unwrap();
    assert_eq!(runs(), 4);

    // Bridgeplay's repairs and its setting for full launches always check.
    write(&data.join("notproton-rebuild"), "");
    launch.run().unwrap();
    assert_eq!(runs(), 5);
    fs::remove_file(data.join("notproton-rebuild")).unwrap();
    launch.run().unwrap();
    assert_eq!(runs(), 6);
    let mut full = fake_launch(&mac, &check);
    full.env.insert("BRIDGEPLAY_FULL_LAUNCH".into(), "1".into());
    full.run().unwrap();
    full.run().unwrap();
    assert_eq!(runs(), 8);
}

#[test]
fn checks_installs_with_the_same_script_as_the_game() {
    let mac = FakeMac::new();
    let check = [
        Path::new("run"),
        Path::new("/legacycompat/iscriptevaluator.exe"),
        Path::new(r"legacycompat\list.vdf"),
    ];
    let launch = fake_launch(&mac, &check);
    let data = mac.steam().join("steamapps/compatdata/225540");
    let script = || {
        let _ = fs::remove_file(launch.tool.join("install-check"));
        assert_eq!(launch.run().unwrap(), 0);
        let script = fs::read_to_string(data.join("script")).unwrap();
        PathBuf::from(script.trim())
    };
    let original = launch.bridgeplay.join("run");
    let copy = launch.tool.join("recorder").join(TOOL).join("run");

    // Bridgeplay's own script sets up new Wine files, and repairs them.
    let settings = data.join("pfx/system.reg");
    fs::remove_file(&settings).unwrap();
    assert_eq!(script(), original);
    write(&settings, "");
    assert_eq!(script(), original);
    write(&settings, "WINE REGISTRY Version 2\n");
    assert_eq!(script(), copy);
    write(&data.join("notproton-rebuild"), "");
    assert_eq!(script(), original);
    fs::remove_file(data.join("notproton-rebuild")).unwrap();

    // The game's copy is the same, so Bridgeplay can skip finished steps.
    let checked = fs::read(&copy).unwrap();
    launch.copy_bridgeplay().unwrap();
    assert_eq!(fs::read(&copy).unwrap(), checked);

    // If it can't be copied, the game uses Bridgeplay's own script too.
    write_script(&original, r#"echo "$0" > "$STEAM_COMPAT_DATA_PATH/script""#);
    assert_eq!(script(), original);
}

/// Acts like Wine's server program: `-p30` starts a server, and `-k` closes
/// it. Each one fails if there's nothing to do. Like Wine's, its server makes a
/// socket and holds a lock in a folder named after the Wine files' place on
/// disk. Every request is saved in `asked`.
const FAKE_WINE_SERVER: &str = r#"
cd "$(dirname "$0")"
echo "$1" >> asked
case "$1" in
-k)
    [ -e running ] || exit 1
    kill -INT "$(cat running)"
    while [ -e running ]; do sleep 0.01; done ;;
*)
    [ ! -e running ] || exit 2
    /usr/bin/python3 server.py < /dev/null > /dev/null 2>&1 &
    while [ ! -e running ]; do sleep 0.01; done ;;
esac
"#;

/// Closes by itself after a minute, in case a test fails.
const FAKE_WINE_SERVER_PROCESS: &str = r#"
import fcntl, os, signal, socket
here = os.getcwd()
files = os.stat(os.environ["WINEPREFIX"])
folder = "servers/server-%x-%x" % (files.st_dev, files.st_ino)
os.makedirs(folder, 0o700, exist_ok=True)
os.chdir(folder)
lock = open("lock", "w")
fcntl.lockf(lock, fcntl.LOCK_EX, 1)
server = socket.socket(socket.AF_UNIX)
server.bind("socket")
signal.signal(signal.SIGINT, lambda *_: None)
signal.signal(signal.SIGALRM, lambda *_: None)
signal.alarm(60)
with open(here + "/starting", "w") as file:
    file.write(str(os.getpid()))
os.rename(here + "/starting", here + "/running")
signal.pause()
os.unlink("socket")
lock.close()
os.unlink(here + "/running")
"#;

/// A game that's ready to start with a saved command, and its fake Wine.
struct FakeWine {
    start: Launch,
    data: PathBuf,
    folder: PathBuf,
    command: String,
}

impl FakeWine {
    fn new(mac: &FakeMac) -> Self {
        let game = game_dir(mac.steam()).join("JustCause3.exe");
        let start = fake_launch(mac, &[Path::new("waitforexitandrun"), &game]);
        let data = mac.steam().join("steamapps/compatdata/225540");
        let folder = mac.home.join("wine");
        write_script(&folder.join("server"), FAKE_WINE_SERVER);
        write(&folder.join("server.py"), FAKE_WINE_SERVER_PROCESS);
        write_script(&folder.join("lib/wine/x86_64-unix/wine"), "");
        let command = format!(
            "WINEPREFIX={}\0WINESERVER={}\0CX_ROOT={}\0/usr/bin/true\0steam.exe\0{}\0",
            data.join("pfx").display(),
            folder.join("server").display(),
            folder.display(),
            game.display()
        );
        Self {
            start,
            data,
            folder,
            command,
        }
    }

    fn server(&self, request: &str) -> bool {
        let status = Command::new(self.folder.join("server"))
            .arg(request)
            .env("WINEPREFIX", self.data.join("pfx"))
            .status();
        let _ = fs::remove_file(self.folder.join("asked"));
        status.unwrap().success()
    }

    fn is_running(&self) -> bool {
        self.folder.join("running").exists()
    }

    /// What the server program has been asked to do since the last time. After
    /// the game, Wine is closed in the background, so this waits for that.
    fn asked(&self) -> String {
        let lock = fs::File::create(self.start.tool.join("closing.lock")).unwrap();
        lock.lock().unwrap();
        let asked = fs::read_to_string(self.folder.join("asked")).unwrap_or_default();
        let _ = fs::remove_file(self.folder.join("asked"));
        asked
    }

    /// The saved command, with a script in place of Bridgeplay's app.
    fn command_with(&self, script: &str) -> String {
        let app = self.folder.join("app");
        write_script(&app, script);
        self.command.replace("/usr/bin/true", app.to_str().unwrap())
    }

    /// Starts the game. Returns whether it used the saved command, rather than
    /// letting Bridgeplay start it.
    fn uses_saved_command(&self) -> bool {
        save_command(&self.start, &self.command);
        let _ = fs::remove_file(self.data.join("runs"));
        assert_eq!(self.start.run().unwrap(), 0);
        !self.data.join("runs").exists()
    }
}

impl Drop for FakeWine {
    fn drop(&mut self) {
        if self.is_running() {
            self.server("-k");
        }
    }
}

#[test]
fn starts_wine_early_only_if_the_saved_command_can_be_used() {
    let mac = FakeMac::new();
    let wine = FakeWine::new(&mac);
    let check = [
        Path::new("run"),
        Path::new("/legacycompat/iscriptevaluator.exe"),
        Path::new(r"legacycompat\list.vdf"),
    ];
    let check = fake_launch(&mac, &check);
    let data = &wine.data;
    write(&data.join("notproton-backend"), "d3dmetal\nauto-detected\n");
    save_command(&wine.start, &wine.command);

    // The first check runs in full, and the rest are skipped.
    check.run().unwrap();
    assert_eq!(wine.asked(), "");
    check.run().unwrap();
    assert_eq!(wine.asked(), "-p30\n");
    assert!(wine.is_running());
    // The game uses that Wine as it is, and closes it at the end.
    assert!(wine.uses_saved_command());
    assert_eq!(wine.asked(), "-k\n");
    assert!(!wine.is_running());

    // Without a game that drew something, the check has to run again.
    let skip_check = || {
        save_command(&wine.start, &wine.command);
        check.run().unwrap();
        wine.asked();
        if wine.is_running() {
            wine.server("-k");
        }
        check.run().unwrap();
        wine.asked()
    };
    assert_eq!(skip_check(), "-p30\n");
    // A different Wine has started since then, so the game can't use it.
    wine.server("-k");
    wine.server("-p30");
    assert!(!wine.uses_saved_command());
    assert_eq!(wine.asked(), "");
    assert!(wine.is_running());
    // This Wine isn't replaced with an early one either.
    save_command(&wine.start, &wine.command);
    check.run().unwrap();
    check.run().unwrap();
    assert_eq!(wine.asked(), "");
    wine.server("-k");

    // Bridgeplay would have to close Wine if any file has changed.
    save_command(&wine.start, &wine.command);
    write(&data.join("notproton-backend"), "dxmt\nauto-detected\n");
    check.run().unwrap();
    assert_eq!(wine.asked(), "");
    write(&data.join("notproton-backend"), "d3dmetal\ncarried over\n");
    let game = game_dir(mac.steam()).join("JustCause3.exe");
    fs::write(&game, "updated").unwrap();
    check.run().unwrap();
    assert_eq!(wine.asked(), "");
}

#[test]
fn closes_only_the_games_own_wine() {
    let mac = FakeMac::new();
    let mut wine = FakeWine::new(&mac);
    // An install check, or another program, left this Wine open. Bridgeplay
    // starts the game, and decides what to do with it.
    assert!(wine.server("-p30"));
    let note = wine.data.join("bridgeplay-warm-server");
    write(&note, "version=1\n");
    assert!(!wine.uses_saved_command());
    assert_eq!(wine.asked(), "");
    assert!(wine.is_running() && note.exists());
    assert!(wine.server("-k"));

    // The game starts its own, which is closed after it.
    let server = wine.folder.join("server");
    let server = server.display();
    wine.command = wine.command_with(&format!("{server} -p30; sleep 0.5"));
    assert!(wine.uses_saved_command());
    assert_eq!(wine.asked(), "-p30\n-k\n");
    assert!(!wine.is_running());

    // If that one closes and another program starts Wine, it's left open.
    let replace = format!("{server} -p30; sleep 0.5; {server} -k; {server} -p30");
    let app = wine.folder.join("app");
    write_script(&app, &replace);
    assert!(wine.uses_saved_command());
    assert_eq!(wine.asked(), "-p30\n-k\n-p30\n");
    assert!(wine.is_running());
}

#[test]
fn a_fast_start_that_crashes_brings_bridgeplay_back() {
    let mac = FakeMac::new();
    let wine = FakeWine::new(&mac);
    let saved = wine.start.tool.join("launch");
    let runs = wine.data.join("runs");
    let last = wine.data.join("bridgeplay-last-launch");
    let folder = mac.paths.bridgeplay_data.join("launchers/225540");
    fs::create_dir_all(&folder).unwrap();
    let log = folder.join("bridgeplay-wine.log");
    let frame = "hook_next_drawable: drawable=yes t=99999999999999";
    let draw = format!("echo '{frame}' > '{}'", log.display());

    // It draws, then crashes, every time. Wine can also exit with 0 after a
    // crash, so then only its log shows it. Bridgeplay's own record still says
    // that its last launch ended well, which would let it skip steps, so that
    // has to go too.
    let fault = "wine: Unhandled page fault on read access to 0000000000000000";
    let message = format!("echo '{fault}' >> '{}'", log.display());
    for (end, code) in [("exit 139", 139), ("exit 1", 1), (message.as_str(), 0)] {
        save_command(&wine.start, &wine.command_with(&format!("{draw}; {end}")));
        let _ = fs::remove_file(&runs);
        assert!(last.exists());
        assert_eq!(wine.start.run().unwrap(), code);
        assert!(!runs.exists() && !saved.exists() && !last.exists(), "{end}");
        assert_eq!(wine.start.run().unwrap(), 0);
        assert!(runs.exists() && !last.exists(), "{end}");
    }

    // A game that ends without an error can start this way again.
    fs::remove_file(&runs).unwrap();
    save_command(&wine.start, &wine.command_with(&draw));
    for _ in 0..2 {
        assert_eq!(wine.start.run().unwrap(), 0);
        assert!(!runs.exists() && saved.exists() && last.exists());
    }

    // Once the launcher sees that the game has gone, it closes Wine. How that
    // ends says nothing about the game. Some Macs, such as GitHub's macOS 15
    // ones, don't show the game, so there the exit code is all there is.
    let server = wine.folder.join("server");
    let start_wine = format!("{} -p30", server.display());
    let bash = visible_bash(&mac);
    let game = format!(
        r"{draw}; (exec -a 'C:\games\JustCause3.exe' '{}' -c 'sleep 2; exit 139'); sleep 1; exit 0",
        bash.display()
    );
    save_command(
        &wine.start,
        &wine.command_with(&format!("{start_wine}; {game}")),
    );
    assert_eq!(wine.start.run().unwrap(), 0);
    assert_eq!(wine.asked(), "-p30\n-k\n");
    let steps = fs::read_to_string(wine.data.join("justonmac-launch.log")).unwrap();
    assert_eq!(saved.exists(), !steps.contains("game quit"), "{steps}");

    // If Wine has already gone by then, there's nothing to close, so the exit
    // code is the game's own.
    save_command(&wine.start, &wine.command_with(&game));
    assert_eq!(wine.start.run().unwrap(), 0);
    assert_eq!(wine.asked(), "");
    assert!(saved.exists());
}

#[test]
fn lets_bridgeplay_start_the_game_while_the_wine_files_are_locked() {
    let mac = FakeMac::new();
    let wine = FakeWine::new(&mac);
    assert!(wine.uses_saved_command());
    for name in [".notproton-prefix.lock", ".notproton-rebuild.lock"] {
        // Bridgeplay's script takes its locks this way.
        let mut holder = Command::new("/bin/sh")
            .args(["-c", r#"exec 8>> "$1"; lockf -s -t 0 8; echo; read line"#])
            .args([OsStr::new("sh"), wine.data.join(name).as_os_str()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = [0];
        holder
            .stdout
            .take()
            .unwrap()
            .read_exact(&mut ready)
            .unwrap();
        assert!(!wine.uses_saved_command(), "{name}");
        drop(holder.stdin.take());
        holder.wait().unwrap();
        assert!(wine.uses_saved_command(), "{name}");
    }
    // Bridgeplay refuses a lock that's a link.
    let lock = wine.data.join(".notproton-prefix.lock");
    fs::remove_file(&lock).unwrap();
    symlink(mac.home.join("elsewhere"), &lock).unwrap();
    assert!(!wine.uses_saved_command());
    assert!(!mac.home.join("elsewhere").exists());
    fs::remove_file(&lock).unwrap();

    // Bridgeplay needs the lock for itself, so it isn't held by then.
    write_script(
        &wine.start.bridgeplay.join("run"),
        r#"lockf -k -s -t 0 "$STEAM_COMPAT_DATA_PATH/.notproton-prefix.lock" true || exit 9
        touch "$STEAM_COMPAT_DATA_PATH/runs""#,
    );
    save_command(&wine.start, &wine.command);
    write(&wine.data.join("bridgeplay-last-launch"), "code=crashed\n");
    let _ = fs::remove_file(wine.data.join("runs"));
    assert_eq!(wine.start.run().unwrap(), 0);
    assert!(wine.data.join("runs").exists());
}

/// Changes a file without changing its size, date or place on disk.
fn change_in_place(path: &Path) {
    let before = fs::metadata(path).unwrap();
    let data = fs::read(path).unwrap();
    fs::write(path, data.iter().map(|byte| !byte).collect::<Vec<_>>()).unwrap();
    let file = fs::File::options().write(true).open(path).unwrap();
    file.set_modified(before.modified().unwrap()).unwrap();
    let after = fs::metadata(path).unwrap();
    assert_eq!((after.ino(), after.len()), (before.ino(), before.len()));
    assert_eq!(after.modified().unwrap(), before.modified().unwrap());
}

#[test]
fn an_updated_runner_needs_bridgeplay() {
    let mac = FakeMac::new();
    let wine = FakeWine::new(&mac);
    let support = &mac.paths.bridgeplay_data;
    let engine = support.join("runners/crossover-winecx-11.17/CrossOver");
    let ntdll = engine.join("lib/wine/x86_64-unix/ntdll.so");
    let app = support.join("launchers/225540/Just Cause 3.app/Contents/MacOS");
    let sources = [
        support.join("bridge/x86_64-unix/lsteamclient.so"),
        support.join("bridge/i386-windows/lsteamclient.dll"),
        support.join("bridge/steam.exe"),
        engine.join("lib/notproton-backends/dxmt/x86_64-windows/d3d11.dll"),
        engine.join("lib/notproton-backends/dxvk/x86_64-windows/d3d11.dll"),
        engine.join("lib/notproton-backends/nvapi-shim/x86_64-windows/nvapi64.dll"),
        engine.join("lib/wine/x86_64-windows/winemetal.dll"),
        engine.join("lib/wine/x86_64-windows/dxgi.dll"),
        engine.join("lib/wine/x86_64-windows/version.dll"),
        engine.join("lib/notproton-backends/int2e-shim/x86_64-windows/version.dll"),
        engine.join("share/wine/wine.inf"),
        ntdll.clone(),
    ];
    for source in &sources {
        write(source, &format!("version 1 of {}", source.display()));
    }
    // Large enough that its contents aren't compared.
    let large = "large ".repeat(200_000);
    write(&sources[3], &large);
    fs::create_dir_all(&app).unwrap();
    fs::hard_link(&ntdll, app.join("ntdll.so")).unwrap();

    for source in &sources {
        let saved = save_command(&wine.start, &wine.command);
        assert!(wine.start.matching(&saved).is_some());
        if source == &sources[3] {
            write(source, &large.to_uppercase());
        } else {
            change_in_place(source);
        }
        assert_eq!(wine.start.matching(&saved), None, "{}", source.display());
    }
    // A new file in the bridge, graphics or Wine matters too.
    for file in [
        support.join("bridge/x86_64-unix/new.so"),
        engine.join("lib/notproton-backends/dxmt/x86_64-windows/new.dll"),
        engine.join("lib/wine/x86_64-unix/new.so"),
    ] {
        let saved = save_command(&wine.start, &wine.command);
        write(&file, "");
        assert_eq!(wine.start.matching(&saved), None, "{}", file.display());
    }

    // Files for Wine's ARM version aren't used. macOS can also update when a
    // file's details last changed, without changing the file.
    let saved = save_command(&wine.start, &wine.command);
    write(&support.join("bridge/aarch64-unix/lsteamclient.so"), "");
    let changed = |path: &Path| {
        let file = fs::metadata(path).unwrap();
        (file.ctime(), file.ctime_nsec())
    };
    let before = changed(&sources[3]);
    fs::hard_link(&sources[3], mac.home.join("another-name")).unwrap();
    assert_ne!(changed(&sources[3]), before);
    assert!(wine.start.matching(&saved).is_some());

    // Each launch can link to this file again, which doesn't change it.
    let saved = save_command(&wine.start, &wine.command);
    fs::hard_link(&ntdll, app.join(".ntdll.so")).unwrap();
    fs::rename(app.join(".ntdll.so"), app.join("ntdll.so")).unwrap();
    assert!(wine.start.matching(&saved).is_some());
    // Reinstalling Wine leaves the app with the old file, even if the new one
    // is the same.
    let folder = ntdll.parent().unwrap();
    let modified = fs::metadata(folder).unwrap().modified().unwrap();
    let copy = mac.home.join("ntdll.so");
    fs::copy(&ntdll, &copy).unwrap();
    fs::rename(&copy, &ntdll).unwrap();
    let opened = fs::File::open(folder).unwrap();
    opened.set_modified(modified).unwrap();
    assert_eq!(wine.start.matching(&saved), None);
    fs::remove_file(app.join("ntdll.so")).unwrap();
    fs::hard_link(&ntdll, app.join("ntdll.so")).unwrap();
    assert!(wine.start.matching(&saved).is_some());
}

#[test]
fn an_install_check_that_changes_wine_needs_bridgeplay() {
    let mac = FakeMac::new();
    let mut wine = FakeWine::new(&mac);
    let check = [
        Path::new("run"),
        Path::new("/legacycompat/iscriptevaluator.exe"),
        Path::new(r"legacycompat\list.vdf"),
    ];
    let check = fake_launch(&mac, &check);
    let data = wine.data.clone();
    let list = mac.steam().join("legacycompat/list.vdf");

    // Bridgeplay turned this on for the game, and remembers that it did.
    let marker = data.join("notproton-disable-hidraw");
    let settings = data.join("pfx/system.reg");
    let hidraw = "\"DisableHidraw\"=dword:00000001\n";
    let on = format!("[System\\\\ControlSet001\\\\Services\\\\winebus]\n{hidraw}");
    wine.start
        .env
        .insert("BRIDGEPLAY_DISABLE_HIDRAW".into(), "1".into());
    write(&marker, "");
    write(&settings, &on);
    let saved = save_command(&wine.start, &wine.command);
    assert!(wine.start.matching(&saved).is_some());
    // The check doesn't get the game's launch options, so it turns it off.
    write(
        &data.join("helper"),
        r#"files="$STEAM_COMPAT_DATA_PATH"
        [ -z "$BRIDGEPLAY_DISABLE_HIDRAW" ] || exit 9
        [ ! -e "$files/notproton-disable-hidraw" ] ||
            sed -i '' /DisableHidraw/d "$files/pfx/system.reg"
        rm -f "$files/notproton-disable-hidraw""#,
    );
    assert_eq!(check.run().unwrap(), 0);
    assert!(!fs::read_to_string(&settings).unwrap().contains(hidraw));
    assert_eq!(wine.start.matching(&saved), None);
    // Bridgeplay turns it on again when it starts the game. The next check is
    // skipped, so the game can use the saved command.
    write(&marker, "");
    write(&settings, &on);
    let saved = save_command(&wine.start, &wine.command);
    assert_eq!(check.run().unwrap(), 0);
    assert!(wine.start.matching(&saved).is_some());

    // A check can replace Wine's own C++ runtime with Microsoft's, which
    // Bridgeplay then tells Wine to use.
    let runtime = data.join("pfx/drive_c/windows/system32/vcruntime140.dll");
    let header = "MZ".repeat(32);
    write(&runtime, &format!("{header}Wine builtin DLL and the rest"));
    let saved = save_command(&wine.start, &wine.command);
    // An update to Wine's own changes nothing for Bridgeplay.
    write(&runtime, &format!("{header}Wine builtin DLL, but newer"));
    assert!(wine.start.matching(&saved).is_some());
    write(&list, "Visual C++");
    write(
        &data.join("helper"),
        r#"echo Microsoft > "$STEAM_COMPAT_DATA_PATH/pfx/drive_c/windows/system32/vcruntime140.dll""#,
    );
    assert_eq!(check.run().unwrap(), 0);
    assert_eq!(wine.start.matching(&saved), None);
    let saved = save_command(&wine.start, &wine.command);
    fs::remove_file(&runtime).unwrap();
    assert_eq!(wine.start.matching(&saved), None);
    // If it's gone, the check that installed it has to run again.
    let runs = || fs::read_to_string(data.join("runs")).unwrap().len();
    let before = runs();
    assert_eq!(check.run().unwrap(), 0);
    assert!(runs() > before && runtime.exists());
}

#[test]
fn restored_or_unfinished_wine_files_need_bridgeplay() {
    let mac = FakeMac::new();
    let wine = FakeWine::new(&mac);
    let (start, data) = (&wine.start, &wine.data);
    let pfx = data.join("pfx");
    write(&pfx.join(".update-timestamp"), "2\n");
    let windows = pfx.join("drive_c/windows");
    let repaired = [
        "syswow64/lsteamclient.dll",
        "syswow64/Steam.dll",
        "syswow64/winemetal.dll",
        "system32/winemetal.dll",
        "system32/version.dll",
    ]
    .map(|name| windows.join(name));
    for file in &repaired {
        write(file, "from Bridgeplay");
    }
    let saved = save_command(start, &wine.command);
    assert!(start.matching(&saved).is_some());

    // Older files put back in the same folder keep its number and dates.
    let folder = fs::metadata(&pfx).unwrap().ino();
    let restore = |path: &Path, old: Option<&str>| {
        let now = fs::read(path).unwrap();
        match old {
            Some(old) => fs::write(path, old).unwrap(),
            None => fs::remove_file(path).unwrap(),
        }
        assert_eq!(start.matching(&saved), None, "{}", path.display());
        fs::write(path, now).unwrap();
        assert!(start.matching(&saved).is_some(), "{}", path.display());
    };
    restore(&pfx.join(".update-timestamp"), Some("1\n"));
    // Bridgeplay repairs these at each of its own launches.
    for file in &repaired {
        restore(file, Some("from the game"));
        restore(file, None);
    }
    restore(&windows.join("system32/user32.dll"), None);
    restore(&windows.join("syswow64/ws2_32.dll"), None);
    for name in ["system.reg", "user.reg", "userdef.reg"] {
        restore(&pfx.join(name), None);
        restore(&pfx.join(name), Some(""));
    }
    // Without a good last launch, Bridgeplay does all of its steps.
    let last = data.join("bridgeplay-last-launch");
    restore(&last, None);
    restore(&last, Some("version=1\ncode=crashed\n"));
    assert_eq!(fs::metadata(&pfx).unwrap().ino(), folder);
    let drive = pfx.join("dosdevices/c:");
    fs::remove_file(&drive).unwrap();
    assert_eq!(start.matching(&saved), None);
    symlink("../drive_c", &drive).unwrap();

    // Bridgeplay was interrupted, and still has to recover or finish.
    for name in [
        "pfx.replaced.123",
        "pfx.seeding.123",
        "notproton-switch",
        "notproton-rebuild",
        "pfx/drive_c/users/.notproton-fold-moving",
    ] {
        assert!(start.matching(&saved).is_some(), "{name}");
        write(&data.join(name), "");
        assert_eq!(start.matching(&saved), None, "{name}");
        fs::remove_file(data.join(name)).unwrap();
    }
    assert!(start.matching(&saved).is_some());
}

#[test]
fn wine_files_without_bridgeplays_user_folder_need_it() {
    let mac = FakeMac::new();
    let wine = FakeWine::new(&mac);
    let users = wine.data.join("pfx/drive_c/users");
    let (link, folder) = (users.join("crossover"), users.join("steamuser"));
    let saved = save_command(&wine.start, &wine.command);
    let matches = || wine.start.matching(&saved).is_some();
    // Saving a game changes nothing.
    write(&folder.join("Documents/save"), "");
    assert!(matches());

    // Without the link, Wine would make a new folder with no saves in it.
    fs::remove_file(&link).unwrap();
    assert!(!matches());
    fs::create_dir(&link).unwrap();
    assert!(!matches());
    fs::remove_dir(&link).unwrap();
    symlink("Public", &link).unwrap();
    assert!(!matches());
    fs::remove_file(&link).unwrap();
    symlink("steamuser", &link).unwrap();
    assert!(matches());

    let moved = mac.home.join("moved");
    fs::rename(&folder, &moved).unwrap();
    assert!(!matches());
    symlink(&moved, &folder).unwrap();
    assert!(!matches());
}

/// Checks that the saved command isn't used if `link` is missing or leads
/// elsewhere, and is used again once it's back.
fn assert_link_matters(wine: &FakeWine, link: &Path) {
    let saved = save_command(&wine.start, &wine.command);
    let matches = || wine.start.matching(&saved).is_some();
    let target = fs::read_link(link).unwrap();
    assert!(matches(), "{}", link.display());
    fs::remove_file(link).unwrap();
    assert!(!matches(), "{}", link.display());
    symlink("/elsewhere", link).unwrap();
    assert!(!matches(), "{}", link.display());
    fs::remove_file(link).unwrap();
    symlink(target, link).unwrap();
    assert!(matches(), "{}", link.display());
}

#[test]
fn a_changed_link_in_the_games_app_needs_bridgeplay() {
    let mac = FakeMac::new();
    let wine = FakeWine::new(&mac);
    let support = &mac.paths.bridgeplay_data;
    let engine = support.join("runners/crossover-winecx-11.17/CrossOver");
    let app = support.join("launchers/225540/Just Cause 3.app");
    fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
    let links = [
        ("Contents/MacOS/x86_64-windows", "lib/wine/x86_64-windows"),
        ("Contents/MacOS/win32u.so", "lib/wine/x86_64-unix/win32u.so"),
        ("share", "share"),
    ];
    for (link, target) in links {
        symlink(engine.join(target), app.join(link)).unwrap();
    }
    for (link, _) in links {
        assert_link_matters(&wine, &app.join(link));
    }
}

#[test]
fn a_changed_game_drive_needs_bridgeplay() {
    let mac = FakeMac::new();
    let mut wine = FakeWine::new(&mac);
    let library = mac.home.join("game-drive");
    fs::create_dir(&library).unwrap();
    // Bridgeplay's note stays the same throughout.
    let note = wine.data.join("notproton-game-drive");
    write(&note, library.to_str().unwrap());
    let drive = wine.data.join("pfx/dosdevices/s:");
    symlink(&library, &drive).unwrap();
    assert_link_matters(&wine, &drive);

    // A new file in the library doesn't matter, nor does whether Steam lists it.
    let saved = save_command(&wine.start, &wine.command);
    write(&library.join("new"), "");
    assert!(wine.start.matching(&saved).is_some());
    let list = OsString::from("STEAM_COMPAT_LIBRARY_PATHS");
    wine.start.env.insert(list, library.into());
    assert!(wine.start.matching(&saved).is_some());
}

#[test]
fn a_crash_counts_however_long_the_game_ran() {
    let short = Duration::from_secs(59);
    let long = Duration::from_secs(60);
    // Signals such as 139, Windows errors such as 5, and the game's own.
    for code in [139, 138, 134, 5, 42, 255] {
        for closed_wine in [false, true] {
            assert!(!ended_well(code, long, closed_wine), "{code}");
            assert!(!ended_well(code, short, closed_wine), "{code}");
        }
    }
    // Closing Wine can end it with these, whatever the game did.
    for code in [0, 1, 131, 137, 143] {
        assert!(ended_well(code, long, true), "{code}");
        assert!(!ended_well(code, short, true), "{code}");
    }
    // Otherwise, the game or macOS did. Bridgeplay only counts 0 as fine.
    for ran in [short, long] {
        assert!(ended_well(0, ran, false));
        for code in [1, 137, 143] {
            assert!(!ended_well(code, ran, false), "{code}");
        }
    }
}

#[test]
fn finds_the_crashes_that_bridgeplay_does_in_wines_log() {
    for line in [
        "wine: Unhandled page fault on execute access to 0 at address 0 (thread 01e4)",
        "0024:Unhandled exception: unimplemented function a.dll.b called",
        "wine: Unhandled illegal instruction at address 0",
        "wine: Unhandled stack overflow",
        "wine: Call from 0 to unimplemented function a.dll.b, aborting",
        "wine: could not load ntdll.so",
        "wine: cannot find L\"C:\\\\a.exe\"",
        "wine: failed to open a.exe",
        "0024:err:module:import_dll Library a.dll not found",
        "0024:err:module:LdrInitializeThunk Importing dlls failed",
        "wine client error:24: read: Connection reset by peer",
    ] {
        assert!(shows_crash(&format!("before\n{line}\nafter")), "{line}");
    }
    for line in [
        "",
        "0024:err:module:other a.dll",
        "wine: configuration in '/pfx' has been updated.",
        "the game says wine: cannot",
        "Unhandled message",
    ] {
        assert!(!shows_crash(&format!("before\n{line}\nafter")), "{line}");
    }
}

#[test]
fn keeps_wine_from_starting_the_game_outside_its_app() {
    let mac = FakeMac::new();
    let app = mac.home.join("game.app/Contents/MacOS");
    let launcher = app.join("launcher");
    let wine = app.join("wine");
    let temp = mac.home.join("temp");
    fs::create_dir(&temp).unwrap();
    write(&wine, "wine");
    let script = format!("export WINELOADER=\"{}\"\n", wine.display());
    write(&launcher, &script);
    let file = fs::metadata(&wine).unwrap();
    let folder = temp.join(format!(
        "winetemp-{}-4-{}-{}",
        file.ino(),
        file.mtime(),
        file.mtime_nsec()
    ));

    // Bridgeplay only does this if the app holds its own copy of Wine's files
    // and uses it.
    symlink("/ntdll.so", app.join("ntdll.so")).unwrap();
    block_loader_links(&launcher, &temp);
    assert!(!folder.exists());
    fs::remove_file(app.join("ntdll.so")).unwrap();
    write(&app.join("ntdll.so"), "");
    write(&launcher, "export WINELOADER=\"/elsewhere/wine\"\n");
    block_loader_links(&launcher, &temp);
    assert!(!folder.exists());

    write(&launcher, &script);
    let is_blocked = || {
        let mode = fs::metadata(&folder).unwrap().permissions().mode();
        mode & 0o777 == 0o500 && fs::read_dir(&folder).unwrap().next().is_none()
    };
    block_loader_links(&launcher, &temp);
    assert!(is_blocked());
    // Links that Wine already made are removed.
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o700)).unwrap();
    write(&folder.join("JustCause3.exe"), "");
    block_loader_links(&launcher, &temp);
    assert!(is_blocked());

    // A link to another folder is left alone.
    let other = mac.home.join("other");
    write(&other.join("file"), "");
    fs::remove_dir(&folder).unwrap();
    symlink(&other, &folder).unwrap();
    block_loader_links(&launcher, &temp);
    assert!(other.join("file").exists());
}

#[test]
fn lets_bridgeplay_start_the_game_if_the_saved_command_cannot() {
    let mac = FakeMac::new();
    let game = game_dir(mac.steam()).join("JustCause3.exe");
    let launch = fake_launch(&mac, &[Path::new("waitforexitandrun"), &game]);
    let data = mac.steam().join("steamapps/compatdata/225540");
    let game = game.to_str().unwrap();
    let pfx = data.join("pfx");
    let pfx = pfx.to_str().unwrap();
    let command = format!("WINEPREFIX={pfx}\0WINESERVER=/s\0/missing/launcher\0{game}\0");
    let key = launch.launch_key().unwrap();
    let saved = launch.tool.join("launch");
    write(&saved, "");
    fs::write(
        &saved,
        [key.as_bytes(), b"\0\0", command.as_bytes()].concat(),
    )
    .unwrap();
    write(&launch.tool.join("install-check"), "old");

    assert_eq!(launch.run().unwrap(), 0);
    let runs = fs::read_to_string(data.join("runs")).unwrap();
    assert_eq!(runs.trim(), "waitforexitandrun");
    assert!(!saved.exists());
    assert!(!launch.tool.join("install-check").exists());
}

#[test]
fn saves_bridgeplays_command_without_steams_private_details() {
    let mac = FakeMac::new();
    let game = game_dir(mac.steam()).join("JustCause3.exe");
    let launch = fake_launch(&mac, &[Path::new("waitforexitandrun"), &game]);
    let original = fs::read(launch.bridgeplay.join("run")).unwrap();

    let copy = launch.copy_bridgeplay().unwrap();
    assert!(copy.ends_with(TOOL));
    let record = mac.home.join("record");
    let status = Command::new(copy.join("run"))
        .args(&launch.args)
        .envs(&launch.env)
        .env("JUSTONMAC_RECORD", &record)
        .status();
    assert!(status.unwrap().success());
    let mode = fs::metadata(&record).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);

    let saved = parse(&fs::read(&record).unwrap()).unwrap();
    let names: Vec<_> = saved
        .env
        .iter()
        .map(|(name, _)| name.to_str().unwrap())
        .collect();
    assert!(names.contains(&"WINEPREFIX"));
    assert!(
        !names.iter().any(|name| name.starts_with("Steam")),
        "{names:?}"
    );
    assert!(saved.env.contains(&("LINES".into(), "one\ntwo".into())));
    assert_eq!(saved.command[0], "/usr/bin/true");
    assert_eq!(saved.command.last().unwrap(), game.as_os_str());

    // Bridgeplay's own script is never changed. If it's different from what
    // this expects, nothing is saved.
    assert_eq!(fs::read(launch.bridgeplay.join("run")).unwrap(), original);
    write_script(&launch.bridgeplay.join("run"), "exit 0");
    assert_eq!(launch.copy_bridgeplay(), None);
}

#[test]
fn uses_the_saved_command_only_if_nothing_has_changed() {
    let mac = FakeMac::new();
    let game = game_dir(mac.steam()).join("JustCause3.exe");
    let mut launch = fake_launch(&mac, &[Path::new("waitforexitandrun"), &game]);
    let game = game.to_str().unwrap();
    let pfx = mac.steam().join("steamapps/compatdata/225540/pfx");
    let pfx = pfx.to_str().unwrap();
    let command = format!("WINEPREFIX={pfx}\0WINESERVER=/s\0/launcher\0steam.exe\0{game}\0");
    let key = launch.launch_key().unwrap();
    let saved = [key.as_bytes(), b"\0\0", command.as_bytes()].concat();
    // A command for another Wine prefix is never used.
    let other = command.replace(pfx, "/p");
    let other = [key.as_bytes(), b"\0\0", other.as_bytes()].concat();
    assert_eq!(launch.matching(&other), None);
    assert_eq!(launch.matching(&saved), parse(command.as_bytes()));
    assert!(launch.matching(&saved).is_some());
    assert_eq!(launch.matching(command.as_bytes()), None);

    // These are different each time, and always come from Steam.
    launch.env.insert("SteamUser".into(), "another".into());
    assert!(launch.matching(&saved).is_some());

    // Steam sometimes leaves this out. The game's own folder says if it moved.
    launch
        .env
        .insert("STEAM_COMPAT_LIBRARY_PATHS".into(), "/games".into());
    assert!(launch.matching(&saved).is_some());
    let install = OsString::from("STEAM_COMPAT_INSTALL_PATH");
    launch.env.insert(install.clone(), "/games/JC3".into());
    assert_eq!(launch.matching(&saved), None);
    launch.env.remove(&install);

    launch.env.insert("BRIDGEPLAY_BENCH".into(), "1".into());
    assert_eq!(launch.matching(&saved), None);
    launch.env.remove(&OsString::from("BRIDGEPLAY_BENCH"));
    assert!(launch.matching(&saved).is_some());

    // This setting asks Bridgeplay to do every step, every time.
    launch
        .env
        .insert("NOTPROTON_FULL_LAUNCH".into(), "1".into());
    assert_eq!(launch.matching(&saved), None);
    launch.env.remove(&OsString::from("NOTPROTON_FULL_LAUNCH"));

    // Bridgeplay rewrites its tool whenever Steam opens. Only a real change
    // matters.
    let run = launch.bridgeplay.join("run");
    let script = fs::read(&run).unwrap();
    fs::remove_file(&run).unwrap();
    write_script(&run, "");
    fs::write(&run, &script).unwrap();
    assert!(launch.matching(&saved).is_some());
    fs::write(&run, [script.as_slice(), b"\n"].concat()).unwrap();
    assert_eq!(launch.matching(&saved), None);
    fs::write(&run, &script).unwrap();
    assert!(launch.matching(&saved).is_some());
    // So does whether it can run.
    fs::set_permissions(&run, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(launch.matching(&saved), None);
    fs::set_permissions(&run, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(launch.matching(&saved).is_some());

    let data = mac.steam().join("steamapps/compatdata/225540");
    // The disk's number can change when the Mac restarts, so it isn't used.
    let disk = fs::metadata(&data).unwrap().dev();
    assert!(!key.contains(&format!(" {disk} ")), "{key}");
    // New Wine files matter, even in a folder with the same name.
    fs::rename(data.join("pfx"), data.join("old")).unwrap();
    set_up_wine_files(&data.join("pfx"));
    assert_eq!(launch.matching(&saved), None);
    fs::remove_dir_all(data.join("pfx")).unwrap();
    fs::rename(data.join("old"), data.join("pfx")).unwrap();
    assert!(launch.matching(&saved).is_some());

    // Bridgeplay's graphics matter, but not why it chose them, which its
    // install check rewrites.
    let backend = data.join("notproton-backend");
    write(
        &backend,
        "d3dmetal\nauto-detected, the engine has D3DMetal\n",
    );
    assert_eq!(launch.matching(&saved), None);
    let key = launch.launch_key().unwrap();
    let saved = [key.as_bytes(), b"\0\0", command.as_bytes()].concat();
    write(&backend, "d3dmetal\ncarried over from the last launch\n");
    assert!(launch.matching(&saved).is_some());
    write(&backend, "dxmt\ncarried over from the last launch\n");
    assert_eq!(launch.matching(&saved), None);
    write(&backend, "d3dmetal\n");
    assert!(launch.matching(&saved).is_some());

    // Bridgeplay has to do any repairs that are waiting.
    write(&data.join("notproton-rebuild"), "");
    assert_eq!(launch.matching(&saved), None);
    fs::remove_file(data.join("notproton-rebuild")).unwrap();
    assert!(launch.matching(&saved).is_some());

    // A pick from Bridgeplay's in-game sidebar, such as a frame limit, that
    // only Bridgeplay's own steps read.
    let picks = mac.paths.bridgeplay_data.join("quick-settings/225540.conf");
    write(&picks, "BRIDGEPLAY_FPS_LIMIT=60");
    assert_eq!(launch.matching(&saved), None);
    fs::remove_file(&picks).unwrap();
    assert!(launch.matching(&saved).is_some());

    let settings = mac.paths.bridgeplay_data.join("gamefixes/225540.conf");
    write(&settings, "BACKEND=dxmt");
    assert_eq!(launch.matching(&saved), None);
    fs::remove_file(&settings).unwrap();

    // Bridgeplay ignores a sidebar file that's a link, and only ignores a
    // large per-game file if it isn't one. So swapping one for a link to the
    // same file matters, both ways.
    let limit = "BRIDGEPLAY_FPS_LIMIT=60\n";
    let large = format!("{limit}{}", "#".repeat(65536));
    for (file, text) in [(&picks, limit), (&settings, &large)] {
        let moved = mac.home.join("moved.conf");
        write(file, text);
        let with_file = save_command(&launch, &command);
        assert!(launch.matching(&with_file).is_some());
        fs::rename(file, &moved).unwrap();
        symlink(&moved, file).unwrap();
        assert_eq!(fs::read_to_string(file).unwrap(), text);
        assert_eq!(launch.matching(&with_file), None, "{}", file.display());

        let with_link = save_command(&launch, &command);
        assert!(launch.matching(&with_link).is_some());
        fs::rename(&moved, file).unwrap();
        assert_eq!(launch.matching(&with_link), None, "{}", file.display());
        assert!(launch.matching(&with_file).is_some());
        fs::remove_file(file).unwrap();
    }
}

#[test]
fn rejects_incomplete_saved_commands() {
    let game = "/launcher\0steam.exe\0/JustCause3.exe\0";
    let wine = "WINEPREFIX=/p\0WINESERVER=/s\0";
    assert!(parse(format!("{wine}{game}").as_bytes()).is_some());
    for damaged in [
        String::new(),
        wine.into(),
        game.into(),
        format!("WINEPREFIX=/p\0{game}"),
        // A name given twice could mean the game gets another prefix.
        format!("{wine}WINEPREFIX=/q\0{game}"),
        format!("{wine}/launcher\0steam.exe\0"),
        format!("{wine}launcher\0steam.exe\0/JustCause3.exe\0"),
        // The end is missing.
        format!("{wine}/launcher\0steam.exe\0/JustCause3.exe"),
    ] {
        assert_eq!(parse(damaged.as_bytes()), None, "{damaged:?}");
    }
}

#[test]
fn only_counts_frames_from_this_launch() {
    let log = "overlay_shim hook_next_drawable: layer=L drawable=yes t=2000\n";
    assert!(drew_after(log, 2000));
    assert!(!drew_after(log, 2001));
    assert!(!drew_after(&log.replace("yes", "no"), 0));
    assert!(!drew_after("", 0));
}

#[test]
fn lists_every_change_and_mentions_rosetta_only_if_needed() {
    let mac = FakeMac::new();
    install_game(mac.steam());
    fs::create_dir_all(&mac.paths.steam_app).unwrap();
    let list = || install(&mac.paths, |changes| Err(changes.into())).unwrap_err();

    let license = mac.paths.program_dir.join("libs/gptk/License.rtf");
    assert!(list().contains(license.to_str().unwrap()));
    assert!(!list().contains("Rosetta"));
    fs::remove_file(&mac.paths.rosetta).unwrap();
    assert!(list().contains("- Install Apple's Rosetta."));

    // Once Bridgeplay works, an update only lists what it changes.
    let updated = FakeMac::new();
    updated.set_up_bridgeplay();
    let update = install(&updated.paths, |changes| Err(changes.into())).unwrap_err();
    assert!(update.contains("faster launcher"), "{update}");
    assert!(
        !update.contains("re-sign") && !update.contains("Rosetta"),
        "{update}"
    );

    // An older Bridgeplay that setup installed is updated. Re-signing Steam
    // is listed again.
    let app = updated.paths.bridgeplay_app().join("Contents/Info.plist");
    let version = |number: &str| {
        let plist = format!(
            r#"<?xml version="1.0"?><plist version="1.0"><dict>
            <key>CFBundleShortVersionString</key><string>{number}</string></dict></plist>"#
        );
        write(&app, &plist);
    };
    version("0.7.71");
    let update = install(&updated.paths, |changes| Err(changes.into())).unwrap_err();
    assert!(
        update.contains("Bridgeplay 0.7.74") && update.contains("re-sign"),
        "{update}"
    );
    version("0.7.74");
    let update = install(&updated.paths, |changes| Err(changes.into())).unwrap_err();
    assert!(!update.contains("re-sign"), "{update}");
    // A newer copy isn't replaced with an older one.
    version("0.10.0");
    let update = install(&updated.paths, |changes| Err(changes.into())).unwrap_err();
    assert!(!update.contains("re-sign"), "{update}");
    // If an update stopped before Steam got it, it isn't finished.
    write(
        &updated.paths.program_dir.join("bridgeplay-update-pending"),
        "0.7.74",
    );
    let update = install(&updated.paths, |changes| Err(changes.into())).unwrap_err();
    assert!(update.contains("re-sign"), "{update}");

    // The window relies on this to put each item on one line.
    for line in list().lines() {
        assert!(line.starts_with("- ") || line.starts_with("  "), "{line}");
    }
}

#[test]
fn shows_messages_in_the_window() {
    thread_local! {
        static SHOWN: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    }
    let mut mac = FakeMac::new();
    mac.set_up_bridgeplay();
    mac.turn_on("needs-permission");
    mac.paths.window = Some(|message| {
        let message = match message {
            Message::Status(text) => format!("Status: {text}"),
            Message::Progress(text) => format!("Progress: {text}"),
        };
        SHOWN.with_borrow_mut(|shown| shown.push(message));
    });

    set_up_bridgeplay(&mac.paths).unwrap();
    let shown = SHOWN.take();
    assert_eq!(shown[0], "Status: Adding Bridgeplay to Steam...");
    // The instructions are one message without Terminal's line breaks, and
    // nothing replaces them while it waits.
    assert!(shown[1].starts_with("Status: macOS needs your permission. In the"));
    assert!(shown[1].ends_with("turn it off and on again. Setup will then continue by itself."));
    assert!(shown[2].starts_with("Progress: ") && shown[2].ends_with("installed into Steam."));
    assert_eq!(shown[3], "Status: Installing Wine (about 530 MB)...");
}

#[test]
fn chooses_where_to_save_files() {
    let mac = FakeMac::new();
    let folder_for = |exe: &str| program_dir_for(&mac.home.join(exe), &mac.home).unwrap();
    let app = "justOnMac.app/Contents/MacOS/justOnMac";

    // The project uses its own program folder.
    assert_eq!(folder_for("run/justOnMac"), mac.paths.program_dir);
    assert_eq!(folder_for(&format!("run/{app}")), mac.paths.program_dir);

    // Everything else uses one folder, wherever it runs from. A folder called
    // "run" isn't always part of the project, and a program folder next door
    // doesn't always belong to this program.
    let usual = mac.home.join("justOnMac/program");
    fs::create_dir_all(mac.home.join("Downloads/program")).unwrap();
    for folder in [
        "justOnMac",
        "Downloads",
        "other/run",
        "AppTranslocation/1/d",
    ] {
        assert_eq!(folder_for(&format!("{folder}/justOnMac")), usual);
        assert_eq!(folder_for(&format!("{folder}/{app}")), usual);
    }

    // A folder that has been used before can be moved, such as to the game's
    // drive.
    let moved = mac.home.join("Drive/justOnMac/program");
    write(&moved.join(".lock"), "");
    assert_eq!(folder_for("Drive/justOnMac/justOnMac"), moved);
    assert_eq!(folder_for(&format!("Drive/justOnMac/{app}")), moved);
}

#[test]
fn creates_its_program_folder() {
    let mac = FakeMac::new();
    install_game(mac.steam());
    mac.set_up_bridgeplay();
    set_up_launcher(&mac.paths).unwrap();
    fs::remove_dir(&mac.paths.program_dir).unwrap();

    install(&mac.paths, approval_is_not_needed).unwrap();
    assert!(mac.paths.program_dir.is_dir());
}

// ---- Installer ----

/// Runs the installer with a fake home folder and a fake download.
fn run_installer(mac: &FakeMac, curl: &str) -> process::Output {
    write_script(&mac.home.join("bin/curl"), curl);
    let path = env::var("PATH").unwrap();
    Command::new("/bin/bash")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/install.sh"))
        .env("HOME", &mac.home)
        .env("PATH", format!("{}/bin:{path}", mac.home.display()))
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

/// Saves a program that prints its version and uses its own exit code. Like
/// the real curl, it saves to the file named after --output.
const FAKE_CURL: &str = r#"
while [ "$1" != "--output" ]; do shift; done
printf '#!/bin/sh\necho "new version"\nexit 3\n' > "$2"
"#;

#[test]
fn installer_installs_updates_and_runs_in_the_same_window() {
    let mac = FakeMac::new();
    let program = mac.home.join("justOnMac/justOnMac");
    let saved = mac.home.join("justOnMac/program/backups/steam_dev.cfg");
    write_script(&program, "echo old version");
    write(&saved, FORCE_WINDOWS);

    // The second time is an update. Both run the new version, return its
    // exit code, and leave everything else alone.
    for _ in 0..2 {
        let output = run_installer(&mac, FAKE_CURL);
        let printed = String::from_utf8(output.stdout).unwrap();
        assert!(printed.ends_with("new version\n"), "{printed}");
        assert_eq!(output.status.code(), Some(3));
        assert_eq!(fs::read_to_string(&saved).unwrap(), FORCE_WINDOWS);
        assert!(!program.with_extension("new").exists());
    }

    // It also works the first time, with no folder.
    fs::remove_dir_all(program.parent().unwrap()).unwrap();
    assert_eq!(run_installer(&mac, FAKE_CURL).status.code(), Some(3));
}

#[test]
fn installer_keeps_the_old_copy_if_the_download_fails() {
    let mac = FakeMac::new();
    let program = mac.home.join("justOnMac/justOnMac");
    write_script(&program, "echo old version");

    let output = run_installer(&mac, &format!("{FAKE_CURL}\nexit 22"));
    assert_eq!(output.status.code(), Some(22));
    let printed = String::from_utf8(output.stdout).unwrap();
    assert!(!printed.contains("version"), "{printed}");
    assert!(
        fs::read_to_string(&program)
            .unwrap()
            .contains("old version")
    );
}

#[test]
fn installer_changes_nothing_if_macos_is_too_old() {
    let mac = FakeMac::new();
    for (version, works) in [("10.15.7", false), ("11.7", false), ("12.0", true)] {
        write_script(&mac.home.join("bin/sw_vers"), &format!("echo {version}"));
        let output = run_installer(&mac, FAKE_CURL);
        assert_eq!(output.status.code(), Some(if works { 3 } else { 1 }));
        assert_eq!(mac.home.join("justOnMac").exists(), works, "{version}");
    }
}

/// macOS hides its own programs' details, but not other programs', such as
/// Wine. A copy signed like Wine works the same way.
fn visible_bash(mac: &FakeMac) -> PathBuf {
    let bash = mac.home.join("bash");
    fs::copy("/bin/bash", &bash).unwrap();
    let signed = Command::new("/usr/bin/codesign")
        .args(["--force", "--sign", "-"])
        .arg(&bash)
        .output()
        .unwrap();
    assert!(signed.status.success());
    bash
}

#[test]
fn reads_another_programs_wine_prefix() {
    let mac = FakeMac::new();
    let mut child = Command::new(visible_bash(&mac))
        .args(["-c", "sleep 5", "WINEPREFIX=/games/two/pfx"])
        .env("WINEPREFIX", "/games/one/pfx")
        .spawn()
        .unwrap();
    // Until the new program has started, the process still shows this one's.
    let wanted = b"WINEPREFIX=/games/one/pfx".to_vec();
    let mut found = Vec::new();
    for _ in 0..100 {
        found = environment(child.id() as i32);
        if found.contains(&wanted) {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    child.kill().unwrap();
    child.wait().unwrap();
    // Some Macs, such as GitHub's macOS 15 ones, don't show other programs'
    // environments. Stop then only closes the game through Wine.
    if found.is_empty() {
        eprintln!("This Mac doesn't show other programs' environments, so this wasn't checked.");
        return;
    }
    assert!(found.contains(&b"WINEPREFIX=/games/one/pfx".to_vec()));
    // Its arguments aren't part of its environment.
    assert!(!found.contains(&b"WINEPREFIX=/games/two/pfx".to_vec()));
    assert!(!found.contains(&b"sleep 5".to_vec()));
    assert!(environment(-1).is_empty());
}

#[test]
fn paces_frames_to_the_display_unless_the_user_chose_a_limit() {
    let mac = FakeMac::new();
    let game = game_dir(mac.steam()).join("JustCause3.exe");
    let start = || fake_launch(&mac, &[Path::new("waitforexitandrun"), &game]);
    let pacer = mac.home.join(LAUNCHER_TOOL).join("pacer.dylib");
    // Bridgeplay's limit, and the libraries Bridgeplay adds to the game.
    let limit = |launch: Launch| {
        let before = launch.env.clone();
        let launch = launch.with_frame_pacer();
        // Everything Steam and the user set is kept. Only the libraries can
        // be added to.
        for (name, value) in &before {
            let after = launch.env[name].to_str().unwrap();
            let value = value.to_str().unwrap();
            if name == "STEAM_DYLD_INSERT_LIBRARIES" {
                assert!(after.starts_with(value), "{after}");
            } else {
                assert_eq!(after, value, "{name:?}");
            }
        }
        let added = launch.env.keys().filter(|name| !before.contains_key(*name));
        let expected = ["BRIDGEPLAY_FPS_LIMIT", "STEAM_DYLD_INSERT_LIBRARIES"];
        for name in added {
            assert!(expected.iter().any(|known| name == known), "{name:?}");
        }
        let get = |name: &str| launch.env.get(OsStr::new(name)).cloned();
        (
            get("BRIDGEPLAY_FPS_LIMIT"),
            get("STEAM_DYLD_INSERT_LIBRARIES"),
        )
    };
    let paced = (None, Some(pacer.clone().into_os_string()));
    assert_eq!(limit(start()), paced);
    // It's a real library, for both kinds of Mac.
    let saved = fs::read(&pacer).unwrap();
    assert_eq!(&saved[..4], &[0xca, 0xfe, 0xba, 0xbe]);
    // After Steam's own overlay, which is kept.
    let mut overlay = start();
    overlay.env.insert(
        "STEAM_DYLD_INSERT_LIBRARIES".into(),
        "/steam/a.dylib:/steam/b.dylib".into(),
    );
    let with_overlay = format!("/steam/a.dylib:/steam/b.dylib:{}", pacer.display());
    assert_eq!(limit(overlay), (None, Some(with_overlay.into())));
    // An older or damaged copy is replaced.
    write(&pacer, "old");
    assert_eq!(limit(start()), paced);
    assert_eq!(fs::read(&pacer).unwrap(), saved);

    // A limit the user chose in Steam's launch options, or turning it off.
    for name in [
        "BRIDGEPLAY_FPS_LIMIT",
        "NOTPROTON_FPS_LIMIT",
        "BRIDGEPLAY_FPS_LIMIT_OFF",
        "NOTPROTON_FPS_LIMIT_OFF",
    ] {
        let mut chosen = start();
        chosen.env.insert(name.into(), "1".into());
        // Only the first is the name this would set.
        let kept = (name == "BRIDGEPLAY_FPS_LIMIT").then(|| OsString::from("1"));
        assert_eq!(limit(chosen), (kept, None), "{name}");
    }

    // Or in Bridgeplay's files, by either name.
    let fixes = mac.paths.bridgeplay_data.join("gamefixes/225540.conf");
    for line in [
        "FPS_LIMIT=90",
        "BRIDGEPLAY_FPS_LIMIT=0",
        "FPS_LIMIT=display",
        "FPS_LIMIT=360",
        "  FPS_LIMIT_OFF=1\r",
        "BRIDGEPLAY_FPS_LIMIT_OFF=0",
        // Bridgeplay's shell drops the rest of a line after a NUL.
        "\x0b FPS_LIMIT=60 \0 junk",
    ] {
        write(&fixes, &format!("RETINA=1\n{line}\n"));
        assert_eq!(limit(start()), (None, None), "{line}");
    }
    // Bridgeplay ignores these lines, so the game would have no limit.
    for line in [
        "NOTPROTON_FPS_LIMIT=60",
        "FPS_LIMIT =60",
        "FPS_LIMIT= 60",
        "fps_limit=60",
        "# FPS_LIMIT=60",
        "FPS_LIMIT=5",
        "FPS_LIMIT=361",
        "FPS_LIMIT=060",
        "FPS_LIMIT=\"60\"",
        "FPS_LIMIT_OFF=yes",
        "\0FPS_LIMIT=60",
    ] {
        write(&fixes, &format!("RETINA=1\n{line}\n"));
        assert_eq!(limit(start()), paced, "{line}");
    }
    let defaults = mac.paths.bridgeplay_data.join("gamefixes/default.conf");
    fs::remove_file(&fixes).unwrap();
    write(&defaults, "FPS_LIMIT=60\n");
    assert_eq!(limit(start()), (None, None));
    // Other settings in those files don't count.
    write(&defaults, "FPS_LIMIT_SOMETHING=1\nRETINA=1\n");
    assert_eq!(limit(start()), paced);
    fs::remove_file(&defaults).unwrap();

    // Frame generation keeps Bridgeplay's limit, whether it's turned on in the
    // launch options or Bridgeplay's files.
    let display = (Some(OsString::from("display")), None);
    for (name, value, expected) in [
        ("BRIDGEPLAY_FRAMEGEN", "1", &display),
        ("NOTPROTON_FRAMEGEN", "adaptive", &display),
        ("BRIDGEPLAY_FRAMEGEN", "0", &paced),
        ("NOTPROTON_FRAMEGEN", "Off", &paced),
    ] {
        let mut chosen = start();
        chosen.env.insert(name.into(), value.into());
        assert_eq!(&limit(chosen), expected, "{name}={value}");
    }
    for (line, expected) in [
        ("FRAMEGEN=2", &display),
        ("BRIDGEPLAY_FRAMEGEN=adaptive", &display),
        ("FRAMEGEN=0", &paced),
        ("FRAMEGEN=4", &paced),
    ] {
        write(&fixes, &format!("{line}\n"));
        assert_eq!(&limit(start()), expected, "{line}");
    }
    // In Bridgeplay's order: the game's own file wins over the global one, a
    // later line over an earlier one, and the launch options over both.
    write(&defaults, "FRAMEGEN=2\n");
    write(&fixes, "FRAMEGEN=0\n");
    assert_eq!(limit(start()), paced);
    write(&fixes, "FRAMEGEN=0\nFRAMEGEN=3\n");
    assert_eq!(limit(start()), display);
    write(&fixes, "FRAMEGEN=3\nFRAMEGEN=0\n");
    assert_eq!(limit(start()), paced);
    fs::remove_file(&fixes).unwrap();
    let mut off = start();
    off.env.insert("BRIDGEPLAY_FRAMEGEN".into(), "0".into());
    assert_eq!(limit(off), paced);
    // NOTPROTON_ wins over BRIDGEPLAY_ when both are set.
    let mut both = start();
    both.env.insert("BRIDGEPLAY_FRAMEGEN".into(), "2".into());
    both.env.insert("NOTPROTON_FRAMEGEN".into(), "0".into());
    assert_eq!(limit(both), paced);
    fs::remove_file(&defaults).unwrap();

    // An empty launch option still wins over the ones after it.
    for (name, other) in [
        ("NOTPROTON_FRAMEGEN", "BRIDGEPLAY_FRAMEGEN"),
        ("NOTPROTON_SUSTAINED", "BRIDGEPLAY_SUSTAINED"),
    ] {
        let mut empty = start();
        empty.env.insert(name.into(), "".into());
        empty.env.insert(other.into(), "1".into());
        assert_eq!(limit(empty), paced, "{name}");
    }
    write(&fixes, "FRAMEGEN=2\nSUSTAINED=1\n");
    let mut empty = start();
    empty.env.insert("BRIDGEPLAY_FRAMEGEN".into(), "".into());
    empty.env.insert("BRIDGEPLAY_SUSTAINED".into(), "".into());
    assert_eq!(limit(empty), paced);
    fs::remove_file(&fixes).unwrap();

    // Sustained performance has its own limit, so it keeps Bridgeplay's. Only
    // exactly 1 turns it on.
    for (name, value, expected) in [
        ("BRIDGEPLAY_SUSTAINED", "1", &display),
        ("NOTPROTON_SUSTAINED", "1", &display),
        ("BRIDGEPLAY_SUSTAINED", "0", &paced),
        ("BRIDGEPLAY_SUSTAINED", "yes", &paced),
    ] {
        let mut chosen = start();
        chosen.env.insert(name.into(), value.into());
        assert_eq!(&limit(chosen), expected, "{name}={value}");
    }
    for (line, expected) in [
        ("SUSTAINED=1", &display),
        ("BRIDGEPLAY_SUSTAINED=1", &display),
        ("SUSTAINED=0", &paced),
        ("SUSTAINED=yes", &paced),
    ] {
        write(&fixes, &format!("{line}\n"));
        assert_eq!(&limit(start()), expected, "{line}");
    }

    // The pacer works with VSync, so it's used whatever the user chose.
    for value in ["0", "1"] {
        write(&fixes, &format!("VSYNC={value}\n"));
        assert_eq!(limit(start()), paced, "{value}");
        fs::remove_file(&fixes).unwrap();
        let mut vsync = start();
        vsync.env.insert("BRIDGEPLAY_VSYNC".into(), value.into());
        assert_eq!(limit(vsync), paced, "{value}");
    }

    // Bridgeplay ignores its per-game files over 64 KiB.
    let padded = |line: &str, size: usize| format!("{line}\n{}", "#".repeat(size - line.len() - 1));
    write(&fixes, &padded("FPS_LIMIT=60", 65536));
    assert_eq!(limit(start()), (None, None));
    write(&fixes, &padded("FPS_LIMIT=60", 65537));
    assert_eq!(limit(start()), paced);
    write(&fixes, &padded("FRAMEGEN=2", 65537));
    assert_eq!(limit(start()), paced);
    // It reads them through links, and with text that isn't UTF-8.
    fs::remove_file(&fixes).unwrap();
    let linked = mac.home.join("linked.conf");
    fs::write(&linked, b"# caf\xe9\nFPS_LIMIT=60\n").unwrap();
    symlink(&linked, &fixes).unwrap();
    assert_eq!(limit(start()), (None, None));
    // It only checks the link's own size, so it reads larger files too. The
    // launcher stops after 1 MiB.
    let filler = "x".repeat(512 * 1024);
    write(&linked, &format!("{filler}\nFPS_LIMIT=60\n{filler}\n"));
    assert_eq!(limit(start()), (None, None));
    write(&linked, &format!("{filler}{filler}\nFPS_LIMIT=60\n"));
    assert_eq!(limit(start()), paced);
    fs::remove_file(&fixes).unwrap();
    // It ignores files it can't read, whatever they say.
    let hide = |path: &Path| {
        fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
        assert!(fs::read(path).is_err());
    };
    for line in ["FPS_LIMIT=60", "FRAMEGEN=2", "SUSTAINED=1"] {
        write(&fixes, line);
        assert_ne!(limit(start()), paced, "{line}");
        hide(&fixes);
        assert_eq!(limit(start()), paced, "{line}");
        fs::remove_file(&fixes).unwrap();
    }
    // It skips anything else, such as a pipe, which would never finish.
    let made = Command::new("/usr/bin/mkfifo").arg(&fixes).status();
    assert!(made.unwrap().success());
    assert_eq!(limit(start()), paced);
    fs::remove_file(&fixes).unwrap();

    // A frame limit picked in Bridgeplay's sidebar that Steam hasn't saved
    // yet, which Bridgeplay applies at the next start.
    let quick = mac.paths.bridgeplay_data.join("quick-settings/225540.conf");
    for (line, expected) in [
        ("BRIDGEPLAY_FPS_LIMIT=60", &(None, None)),
        (" BRIDGEPLAY_FPS_LIMIT=0\r", &(None, None)),
        ("BRIDGEPLAY_FPS_LIMIT_OFF=1", &(None, None)),
        // Bridgeplay reads only BRIDGEPLAY_ names and valid values there.
        ("FPS_LIMIT=60", &paced),
        ("BRIDGEPLAY_FPS_LIMIT=5", &paced),
        ("BRIDGEPLAY_PERF_OVERLAY=1", &paced),
    ] {
        write(&quick, &format!("{line}\n"));
        assert_eq!(&limit(start()), expected, "{line}");
    }
    // It ignores that file if it's over 4 KiB or a link.
    write(&quick, &padded("BRIDGEPLAY_FPS_LIMIT=60", 4096));
    assert_eq!(limit(start()), (None, None));
    write(&quick, &padded("BRIDGEPLAY_FPS_LIMIT=60", 4097));
    assert_eq!(limit(start()), paced);
    // Or if it can't be read.
    write(&quick, "BRIDGEPLAY_FPS_LIMIT=60\n");
    hide(&quick);
    assert_eq!(limit(start()), paced);
    fs::remove_file(&quick).unwrap();
    write(&linked, "BRIDGEPLAY_FPS_LIMIT=60\n");
    symlink(&linked, &quick).unwrap();
    assert_eq!(limit(start()), paced);
    fs::remove_file(&quick).unwrap();

    // If the pacer can't be saved, Bridgeplay's limit is used.
    fs::remove_file(&pacer).unwrap();
    let tool = mac.home.join(LAUNCHER_TOOL);
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o555)).unwrap();
    let unsaved = limit(start());
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(unsaved, display);
    assert!(!pacer.exists());

    // Steam's install check, and other games that use this launcher, are left
    // alone.
    let check = [
        Path::new("run"),
        Path::new("/legacycompat/iscriptevaluator.exe"),
    ];
    assert_eq!(limit(fake_launch(&mac, &check)), (None, None));
    let mut other = start();
    other
        .env
        .insert("STEAM_COMPAT_APP_ID".into(), "1234".into());
    assert_eq!(limit(other), (None, None));
}

#[test]
fn bridgeplay_gets_the_users_settings_unchanged() {
    let mac = FakeMac::new();
    let game = game_dir(mac.steam()).join("JustCause3.exe");
    let start = || fake_launch(&mac, &[Path::new("waitforexitandrun"), &game]);
    let script = format!(
        "env | grep -E '^(BRIDGEPLAY|NOTPROTON)_' | sort > \"$STEAM_COMPAT_DATA_PATH/settings\"
        {FAKE_BRIDGEPLAY}"
    );
    write_script(&start().bridgeplay.join("run"), &script);
    let settings = mac.steam().join("steamapps/compatdata/225540/settings");

    let display = "BRIDGEPLAY_FPS_LIMIT=display";
    for (chosen, added) in [
        (vec![], None),
        (vec!["BRIDGEPLAY_VSYNC=0"], None),
        (vec!["BRIDGEPLAY_VSYNC=1"], None),
        (vec!["NOTPROTON_VSYNC=1"], None),
        (vec!["BRIDGEPLAY_VSYNC="], None),
        (vec!["BRIDGEPLAY_VSYNC=1", "NOTPROTON_VSYNC=0"], None),
        (vec!["BRIDGEPLAY_FPS_LIMIT=60", "BRIDGEPLAY_VSYNC=1"], None),
        (vec!["BRIDGEPLAY_FPS_LIMIT="], None),
        (vec!["NOTPROTON_FPS_LIMIT=90"], None),
        (vec!["BRIDGEPLAY_FPS_LIMIT_OFF=1"], None),
        (vec!["BRIDGEPLAY_FRAMEGEN=Off"], None),
        (vec!["BRIDGEPLAY_FRAMEGEN=2", "NOTPROTON_FRAMEGEN="], None),
        (
            vec!["BRIDGEPLAY_FPS_LIMIT=60", "BRIDGEPLAY_FRAMEGEN=2"],
            None,
        ),
        // Bridgeplay's limit is added next to these.
        (
            vec!["BRIDGEPLAY_FRAMEGEN=2", "BRIDGEPLAY_VSYNC=1"],
            Some(display),
        ),
        (
            vec!["NOTPROTON_FRAMEGEN=adaptive", "NOTPROTON_VSYNC=0"],
            Some(display),
        ),
        (
            vec!["BRIDGEPLAY_SUSTAINED=1", "BRIDGEPLAY_VSYNC=1"],
            Some(display),
        ),
    ] {
        let mut launch = start();
        for option in &chosen {
            let (name, value) = option.split_once('=').unwrap();
            launch.env.insert(name.into(), value.into());
        }
        assert_eq!(launch.with_frame_pacer().run().unwrap(), 0);
        let mut expected = chosen.clone();
        expected.extend(added);
        expected.sort_unstable();
        let passed = fs::read_to_string(&settings).unwrap();
        let mut passed: Vec<_> = passed.lines().collect();
        passed.sort_unstable();
        assert_eq!(passed, expected);
    }
}

/// Runs the pacer's own code with a simulated game, display and clock. The
/// scenarios are in pacer.m, next to this file.
#[test]
fn paces_a_simulated_game() {
    let mac = FakeMac::new();
    let program = mac.home.join("pacer-test");
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/pacer.m");
    let built = Command::new("/usr/bin/xcrun")
        .args(["clang", "-O2", "-Wall", "-lobjc"])
        .args(["-framework", "CoreFoundation"])
        .args(["-framework", "CoreGraphics", "-o"])
        .args([&program, &source])
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let run = Command::new(&program).output().unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stdout)
    );
}

#[test]
fn turns_the_games_vsync_off_once() {
    let mac = FakeMac::new();
    let game = game_dir(mac.steam()).join("JustCause3.exe");
    let launch = fake_launch(&mac, &[Path::new("waitforexitandrun"), &game]);

    // The game's own setting is turned off once, after the game has saved it.
    let data = mac.steam().join("steamapps/compatdata/225540");
    let settings = data.join(
        "pfx/drive_c/users/steamuser/Documents/Square Enix/Just Cause 3/Saves/0/settings.json",
    );
    launch.turn_off_game_vsync();
    assert!(!settings.exists());
    let on =
        "{\r\n\t\"DisplayFullscreen\": 1,\r\n\t\"DisplayVSync\": 1,\r\n\t\"DisplayGamma\": 50\r\n}";
    write(&settings, on);
    launch.turn_off_game_vsync();
    assert_eq!(
        fs::read_to_string(&settings).unwrap(),
        on.replace("VSync\": 1", "VSync\": 0")
    );
    // If the user turns it back on, it stays on.
    write(&settings, on);
    launch.turn_off_game_vsync();
    assert_eq!(fs::read_to_string(&settings).unwrap(), on);

    // A setting it doesn't recognise is left alone and tried again later.
    fs::remove_file(launch.tool.join("game-vsync-off")).unwrap();
    write(&settings, "{\"DisplayVSync\": true}");
    launch.turn_off_game_vsync();
    assert!(!launch.tool.join("game-vsync-off").exists());
    write(&settings, "{\"DisplayVSync\":1}");
    launch.turn_off_game_vsync();
    assert_eq!(
        fs::read_to_string(&settings).unwrap(),
        "{\"DisplayVSync\":0}"
    );
    assert_eq!(vsync_value("{\"DisplayVSync\": 12}"), None);
    for odd in ["0.5", "1e1", "1.0", "true"] {
        assert_eq!(
            vsync_value(&format!("{{\"DisplayVSync\": {odd}}}")),
            None,
            "{odd}"
        );
    }
}

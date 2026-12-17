mod docs_images;
mod icons;

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::{env, fs};

const USAGE: &str = "\
usage: cargo xtask lint
       cargo xtask e2e [up | down | logs | all]
       cargo xtask screenshots
       cargo xtask demo-video
       cargo xtask docs-images
       cargo xtask icons
       cargo xtask package
       cargo xtask version
       cargo xtask bump-version [--dry-run] (--major | --minor | --patch | <version>)

lint       cargo fmt --check, then clippy with the e2e and snapshot features and -D warnings, as CI runs them.
e2e        The PostgreSQL, MySQL, MariaDB, libSQL and ClickHouse suites, against the stack in docker-compose.yml. up,
           down and logs manage the stack (COMPOSE=\"podman compose\" swaps the tool); all brings it up, runs the
           suites and tears it down. BARSQL_E2E_MSSQL=1 adds SQL Server, as Azure SQL Edge on arm64.
screenshots
           The README's and landing page's screenshots, as 1920 × 1080 lossless WebPs in docs/screenshots.
           Restores fixtures/screenshots/forum.sql into the stack's PostgreSQL, plays the scenes in a hidden window
           of a snapshot build on a copy of fixtures/screenshots/data, and runs docs-images.
demo-video The demo video, as a 1920 × 1080 MP4 in target/demo-video/BarSQL-demo.mp4. Starts the stack's PostgreSQL,
           MySQL, ClickHouse, libSQL and SQL Server, restores the forum database with fixtures/demo-video/staging.sql,
           tours the app in a hidden window of a snapshot build on a copy of fixtures/demo-video/data, and encodes the
           frames with ffmpeg (FFMPEG swaps the binary). Copies it to docs/demo.mp4, with its chapter times in
           docs/demo-chapters.json. The stack stays up; BARSQL_E2E_MSSQL=1 cargo xtask e2e down stops it.
docs-images
           From the screenshots in docs/screenshots: 640, 800 and 1280px copies of each, the close-ups in the
           landing page's tour and a 1200 × 630 link preview.
icons      Every icon file from packaging/icon.svg: the macOS .icns on Apple's grid, the Windows .ico and the Linux
           PNGs from the stack without its tile, the About dialog's and the landing page's copies, and the title
           bar's dark and light marks.
package    This OS's release packages, in target/package/dist.

The version lives in [workspace.package] in Cargo.toml; Cargo.lock repeats it for every workspace
crate, and the package scripts read it from there.

  --major     1.5.3 -> 2.0.0
  --minor     1.5.3 -> 1.6.0
  --patch     1.5.3 -> 1.5.4
  <version>   an explicit version, e.g. 1.6.0";

const LINT_FEATURES: &str = "barsql-db/e2e,barsql-app/e2e,barsql-ui/e2e,barsql/snapshot";
// The screenshots' and the demo video's window, in points. Both come out at 1920 × 1080 pixels.
const SNAPSHOT_SIZE: &str = "1920x1080";
// Optimized in snapshot runs only, whose GPU readback and PNG encoding go pixel by pixel: 50 ms a frame, not 450.
const SNAPSHOT_OPTIMIZED: [&str; 7] =
    ["gpui_platform_apple", "gpui_renderer_d3d11", "image", "png", "fdeflate", "crc32fast", "simd-adler32"];

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("lint") => lint(),
        Some("e2e") => e2e(args.get(1).map(String::as_str)),
        Some("screenshots") => screenshots(),
        Some("demo-video") => demo_video(),
        Some("docs-images") => docs_images::run(&workspace()),
        Some("icons") => icons::run(&workspace()),
        Some("package") => package(),
        Some("bump-version") => bump_version(&args[1..]),
        Some("version") => current(&workspace()).map(|version| println!("{version}")),
        _ => Err(USAGE.to_string()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf()
}

fn run(program: &str, args: &[&str]) -> Result<(), String> {
    run_with(program, args, None, &[])
}

// `stdin` feeds the program a file.
fn run_with(program: &str, args: &[&str], stdin: Option<&Path>, envs: &[(&str, &Path)]) -> Result<(), String> {
    let name = Path::new(program).file_name().and_then(|name| name.to_str()).unwrap_or(program);
    eprintln!("> {name} {}", args.join(" "));
    let mut command = Command::new(program);
    command.args(args).current_dir(workspace()).envs(envs.iter().copied());
    if let Some(path) = stdin {
        command.stdin(fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?);
    }
    let status = command.status().map_err(|e| format!("{program}: {e}"))?;
    status.success().then_some(()).ok_or_else(|| format!("{program} {}: {status}", args.join(" ")))
}

fn cargo(args: &[&str]) -> Result<(), String> {
    run(&env::var("CARGO").unwrap_or_else(|_| "cargo".into()), args)
}

fn lint() -> Result<(), String> {
    cargo(&["fmt", "--all", "--check"])?;
    cargo(&["clippy", "--workspace", "--all-targets", "--locked", "--features", LINT_FEATURES, "--", "-D", "warnings"])
}

fn e2e(step: Option<&str>) -> Result<(), String> {
    match step {
        None => e2e_suites(),
        Some("up") => compose(&["up", "-d", "--wait"]),
        Some("down") => compose(&["down", "-v"]),
        Some("logs") => compose(&["logs", "--no-color"]),
        Some("all") => {
            let suites = compose(&["up", "-d", "--wait"]).and_then(|()| e2e_suites());
            let down = compose(&["down", "-v"]);
            suites.and(down)
        }
        Some(_) => Err(USAGE.to_string()),
    }
}

fn e2e_suites() -> Result<(), String> {
    cargo(&["test", "-p", "barsql-db", "-p", "barsql-app", "--features", "barsql-db/e2e,barsql-app/e2e"])?;
    cargo(&["test", "-p", "barsql-ui", "--features", "e2e", "scenarios::engines"])
}

fn compose(args: &[&str]) -> Result<(), String> {
    compose_with(args, None, &mssql_env())
}

fn compose_with(args: &[&str], stdin: Option<&Path>, envs: &[(&str, &Path)]) -> Result<(), String> {
    let tool = env::var("COMPOSE").unwrap_or_else(|_| "docker compose".into());
    let mut words = tool.split_whitespace();
    let program = words.next().ok_or("COMPOSE is empty")?;
    let args: Vec<&str> = words.chain(args.iter().copied()).collect();
    run_with(program, &args, stdin, envs)
}

fn mssql_env() -> Vec<(&'static str, &'static Path)> {
    match env::var("BARSQL_E2E_MSSQL").as_deref() {
        Ok("1") => mssql_profile(),
        _ => Vec::new(),
    }
}

// SQL Server's image is amd64 only. Azure SQL Edge runs the same engine on arm64, so it stands in there.
fn mssql_profile() -> Vec<(&'static str, &'static Path)> {
    let mut envs = vec![("COMPOSE_PROFILES", Path::new("mssql"))];
    if env::consts::ARCH == "aarch64" && env::var_os("MSSQL_IMAGE").is_none() {
        envs.push(("MSSQL_IMAGE", Path::new("mcr.microsoft.com/azure-sql-edge:latest")));
        envs.push(("MSSQL_PLATFORM", Path::new("linux/arm64")));
    }
    envs
}

fn screenshots() -> Result<(), String> {
    let root = workspace();
    let fixtures = root.join("fixtures/screenshots");
    compose(&["up", "-d", "--wait", "postgres"])?;
    restore_forum(&[])?;
    let (data, shots) = (root.join("target/screenshots/BarSQL-data"), root.join("target/screenshots/png"));
    fresh_dir(&data)?;
    fresh_dir(&shots)?;
    copy_dir(&fixtures.join("data"), &data)?;
    let envs = [
        ("BARSQL_DATA_DIR", data.as_path()),
        ("BARSQL_SCREENSHOTS", shots.as_path()),
        ("BARSQL_SNAPSHOT_SIZE", Path::new(SNAPSHOT_SIZE)),
    ];
    run_snapshot(&envs)?;
    docs_images::keep(&shots, &root)?;
    docs_images::run(&root)
}

fn run_snapshot(envs: &[(&str, &Path)]) -> Result<(), String> {
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let optimized: Vec<String> =
        SNAPSHOT_OPTIMIZED.iter().map(|name| format!("profile.dev.package.{name}.opt-level=3")).collect();
    let mut args = vec!["run", "-p", "barsql", "--features", "snapshot"];
    for config in &optimized {
        args.extend(["--config", config]);
    }
    run_with(&cargo, &args, None, envs)
}

// Encodes at 1080p30, from frames at the display's scale.
fn demo_video() -> Result<(), String> {
    let ffmpeg = env::var("FFMPEG").unwrap_or_else(|_| "ffmpeg".into());
    if Command::new(&ffmpeg).arg("-version").output().is_err() {
        return Err(format!(
            "{ffmpeg} not found. Install ffmpeg (brew install ffmpeg, winget install ffmpeg) or set FFMPEG"
        ));
    }
    let root = workspace();
    let services = ["up", "-d", "--wait", "postgres", "mysql", "clickhouse", "turso", "mssql"];
    compose_with(&services, None, &mssql_profile())?;
    restore_forum(&[root.join("fixtures/demo-video/staging.sql")])?;
    let out = root.join("target/demo-video");
    let (data, frames) = (out.join("BarSQL-data"), out.join("frames"));
    fresh_dir(&data)?;
    fresh_dir(&frames)?;
    copy_dir(&root.join("fixtures/demo-video/data"), &data)?;
    let envs = [
        ("BARSQL_DATA_DIR", data.as_path()),
        ("BARSQL_DEMO_VIDEO", frames.as_path()),
        ("BARSQL_SNAPSHOT_SIZE", Path::new(SNAPSHOT_SIZE)),
    ];
    run_snapshot(&envs)?;
    let list = frames.join("frames.ffconcat");
    let video = out.join("BarSQL-demo.mp4");
    // BT.709, as players assume for HD, tagged on the frames for x264; scaled once, before fps repeats frames.
    // accurate_rnd, as x86 builds otherwise truncate the chroma and tint the panels.
    let filters = "scale=1920:1080:flags=lanczos+accurate_rnd:out_color_matrix=bt709,format=yuv420p,\
                   setparams=colorspace=bt709:color_primaries=bt709:color_trc=bt709,fps=30";
    let encoded = video.to_string_lossy();
    let input =
        ["-y", "-hide_banner", "-loglevel", "warning", "-f", "concat", "-safe", "0", "-i", &list.to_string_lossy()];
    let output = ["-vf", filters, "-c:v", "libx264", "-preset", "slow", "-crf", "20", "-movflags", "+faststart"];
    run(&ffmpeg, &[&input[..], &output[..], &[&*encoded]].concat())?;
    println!("saved {encoded}");
    // The landing page plays this copy, and its chapters start it at these times.
    let page = root.join("docs/demo.mp4");
    fs::copy(&video, &page).map_err(|e| format!("{}: {e}", page.display()))?;
    report(&page);
    let chapters = root.join("docs/demo-chapters.json");
    fs::copy(frames.join("chapters.json"), &chapters).map_err(|e| format!("{}: {e}", chapters.display()))?;
    report(&chapters);
    Ok(())
}

// A fresh forum database, then `extra` in it, as rolled-back inserts still move its sequences.
fn restore_forum(extra: &[PathBuf]) -> Result<(), String> {
    let psql = ["exec", "-T", "postgres", "psql", "-U", "postgres", "-q", "-v", "ON_ERROR_STOP=1"];
    compose(&[&psql[..], &["-c", "DROP DATABASE IF EXISTS forum WITH (FORCE)"]].concat())?;
    compose(&[&psql[..], &["-c", "CREATE DATABASE forum"]].concat())?;
    let forum = workspace().join("fixtures/screenshots/forum.sql");
    for script in std::iter::once(&forum).chain(extra) {
        compose_with(&[&psql[..], &["-d", "forum"]].concat(), Some(script), &mssql_env())?;
    }
    Ok(())
}

fn fresh_dir(path: &Path) -> Result<(), String> {
    if path.exists() {
        fs::remove_dir_all(path).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    Ok(())
}

fn copy_dir(from: &Path, to: &Path) -> Result<(), String> {
    fs::create_dir_all(to).map_err(|e| format!("{}: {e}", to.display()))?;
    for entry in fs::read_dir(from).map_err(|e| format!("{}: {e}", from.display()))? {
        let path = entry.map_err(|e| format!("{}: {e}", from.display()))?.path();
        let target = to.join(path.file_name().unwrap_or_default());
        if path.is_dir() {
            copy_dir(&path, &target)?;
        } else {
            fs::copy(&path, &target).map_err(|e| format!("{}: {e}", path.display()))?;
        }
    }
    Ok(())
}

fn package() -> Result<(), String> {
    let script = format!("scripts/package-{}.sh", env::consts::OS);
    if !workspace().join(&script).exists() {
        return Err(format!("no {script} for this OS"));
    }
    let bash = match (cfg!(windows), env::var_os("PATH")) {
        (true, Some(path)) => git_bash(&path, &env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into())),
        _ => None,
    };
    run(bash.as_deref().and_then(Path::to_str).unwrap_or("bash"), &[&script])
}

// Windows finds System32's WSL launcher before any `bash` on PATH, so look for Git Bash by hand.
fn git_bash(path: &std::ffi::OsStr, system_root: &str) -> Option<PathBuf> {
    let system_root = system_root.to_lowercase();
    env::split_paths(path).filter(|dir| !dir.to_string_lossy().to_lowercase().starts_with(&system_root)).find_map(
        |dir| {
            let own = dir.join("bash.exe");
            let beside_git =
                dir.join("git.exe").is_file().then(|| dir.parent().map(|git| git.join("bin").join("bash.exe")));
            [Some(own), beside_git.flatten()].into_iter().flatten().find(|bash| bash.is_file())
        },
    )
}

fn current(root: &Path) -> Result<String, String> {
    let manifest = read(&root.join("Cargo.toml"))?;
    workspace_version(&manifest).map(str::to_string).ok_or("no version in [workspace.package]".into())
}

fn bump_version(args: &[String]) -> Result<(), String> {
    let dry_run = args.iter().any(|arg| arg == "--dry-run");
    let rest: Vec<&str> = args.iter().map(String::as_str).filter(|arg| *arg != "--dry-run").collect();
    let [request] = rest.as_slice() else { return Err(USAGE.to_string()) };
    let root = workspace();
    let (manifest_path, lock_path) = (root.join("Cargo.toml"), root.join("Cargo.lock"));
    let manifest = read(&manifest_path)?;
    let old = workspace_version(&manifest).ok_or("no version in [workspace.package]")?.to_string();
    let new = next_version(&old, request)?;
    if new == old {
        return Err(format!("the version is already {old}"));
    }
    let manifest = set_workspace_version(&manifest, &new)?;
    let lock = set_lock_versions(&read(&lock_path)?, &old, &new)?;
    println!("{old} -> {new}");
    if dry_run {
        println!("dry run: nothing written");
        return Ok(());
    }
    write(&manifest_path, &manifest)?;
    write(&lock_path, &lock)?;
    println!("updated Cargo.toml and Cargo.lock");
    println!("next: commit, then git tag v{new} && git push origin v{new}");
    Ok(())
}

fn read(path: &Path) -> Result<String, String> {
    fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))
}

fn write(path: &Path, text: &str) -> Result<(), String> {
    fs::write(path, text).map_err(|e| format!("{}: {e}", path.display()))
}

fn report(path: &Path) {
    let size = fs::metadata(path).map(|meta| meta.len()).unwrap_or_default();
    println!("{} ({} KB)", path.display(), size.div_ceil(1024));
}

#[derive(Debug, PartialEq)]
struct Version {
    major: u64,
    minor: u64,
    patch: u64,
}

fn parse(text: &str) -> Option<Version> {
    let mut parts = text.split('.').map(|part| {
        let simple =
            !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()) && (part == "0" || !part.starts_with('0'));
        simple.then(|| part.parse::<u64>().ok()).flatten()
    });
    let (Some(Some(major)), Some(Some(minor)), Some(Some(patch)), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    Some(Version { major, minor, patch })
}

fn next_version(current: &str, request: &str) -> Result<String, String> {
    let Some(Version { major, minor, patch }) = parse(current) else {
        return Err(format!("the current version {current:?} is not X.Y.Z"));
    };
    let next = match request {
        "--major" => format!("{}.0.0", major + 1),
        "--minor" => format!("{major}.{}.0", minor + 1),
        "--patch" => format!("{major}.{minor}.{}", patch + 1),
        flag if flag.starts_with("--") => return Err(USAGE.to_string()),
        explicit => {
            let explicit = explicit.strip_prefix('v').unwrap_or(explicit);
            parse(explicit).ok_or_else(|| format!("{explicit:?} is not X.Y.Z"))?;
            explicit.to_string()
        }
    };
    Ok(next)
}

fn workspace_package(manifest: &str) -> impl Iterator<Item = &str> {
    manifest
        .lines()
        .skip_while(|line| line.trim() != "[workspace.package]")
        .skip(1)
        .take_while(|line| !line.trim_start().starts_with('['))
}

fn version_value(line: &str) -> Option<&str> {
    let value = line.strip_prefix("version")?.trim_start().strip_prefix('=')?.trim();
    value.strip_prefix('"')?.strip_suffix('"')
}

fn workspace_version(manifest: &str) -> Option<&str> {
    workspace_package(manifest).find_map(version_value)
}

fn set_workspace_version(manifest: &str, new: &str) -> Result<String, String> {
    let line = workspace_package(manifest)
        .find(|line| version_value(line).is_some())
        .ok_or("no version in [workspace.package]")?;
    let at = line.as_ptr() as usize - manifest.as_ptr() as usize;
    Ok(format!("{}version = \"{new}\"{}", &manifest[..at], &manifest[at + line.len()..]))
}

// Lock entries without a `source` are the workspace's own crates.
fn set_lock_versions(lock: &str, old: &str, new: &str) -> Result<String, String> {
    let (from, to) = (format!("version = \"{old}\""), format!("version = \"{new}\""));
    let mut out = String::with_capacity(lock.len());
    let mut changed = 0;
    let mut lines = lock.split_inclusive('\n').peekable();
    while lines.peek().is_some() {
        let mut block = Vec::new();
        while let Some(line) = lines.next_if(|line| !line.trim_end().is_empty()) {
            block.push(line);
        }
        let local = block.first().is_some_and(|line| line.trim_end() == "[[package]]")
            && !block.iter().any(|line| line.starts_with("source = "));
        for line in block {
            if local && line.trim_end() == from {
                out.push_str(&line.replacen(&from, &to, 1));
                changed += 1;
            } else {
                out.push_str(line);
            }
        }
        while let Some(line) = lines.next_if(|line| line.trim_end().is_empty()) {
            out.push_str(line);
        }
    }
    if changed == 0 {
        return Err(format!("no workspace crate in Cargo.lock has version {old}"));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_bump_raises_one_part() {
        let cases = [
            ("1.5.3", "--major", "2.0.0"),
            ("1.5.3", "--minor", "1.6.0"),
            ("1.5.3", "--patch", "1.5.4"),
            ("0.1.0", "2.0.0", "2.0.0"),
            ("0.1.0", "v2.0.0", "2.0.0"),
        ];
        for (current, request, next) in cases {
            assert_eq!(next_version(current, request).as_deref(), Ok(next), "{current} {request}");
        }
    }

    #[test]
    fn bad_versions_and_requests_are_refused() {
        for request in ["2.0", "2.0.0.0", "02.0.0", "2.0.0-", "2.0.0-rc.1", "2.0.0+build", "--huge"] {
            assert!(next_version("1.5.3", request).is_err(), "{request}");
        }
        assert!(next_version("2.0.0-rc.1", "--patch").is_err(), "the current version must be X.Y.Z");
    }

    #[test]
    fn only_the_workspace_version_and_its_lock_entries_change() {
        let manifest = "[workspace]\nmembers = [\"crates/*\"]\n\n[workspace.package]\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace.dependencies]\nfoo = { version = \"0.1.0\" }\n";
        assert_eq!(workspace_version(manifest), Some("0.1.0"));
        let bumped = set_workspace_version(manifest, "2.0.0").unwrap();
        assert_eq!(bumped, manifest.replacen("version = \"0.1.0\"\nedition", "version = \"2.0.0\"\nedition", 1));

        let lock = "version = 4\n\n[[package]]\nname = \"serde\"\nversion = \"0.1.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n\n[[package]]\nname = \"barsql\"\nversion = \"0.1.0\"\ndependencies = [\n \"serde\",\n]\n";
        let expected =
            lock.replacen("name = \"barsql\"\nversion = \"0.1.0\"", "name = \"barsql\"\nversion = \"2.0.0\"", 1);
        assert_eq!(set_lock_versions(lock, "0.1.0", "2.0.0"), Ok(expected));
    }

    #[test]
    fn git_bash_skips_the_system_folder_and_is_found_beside_git() {
        let root = env::temp_dir().join(format!("xtask-git-bash-{}", std::process::id()));
        let (system, git_cmd, git_bin) = (root.join("Windows/System32"), root.join("Git/cmd"), root.join("Git/bin"));
        for dir in [&system, &git_cmd, &git_bin] {
            fs::create_dir_all(dir).unwrap();
        }
        for file in [system.join("bash.exe"), git_cmd.join("git.exe"), git_bin.join("bash.exe")] {
            fs::write(file, "").unwrap();
        }
        let path = env::join_paths([&system, &git_cmd]).unwrap();
        let system_root = root.join("WINDOWS").to_string_lossy().into_owned();
        let found = git_bash(&path, &system_root);
        let alone = git_bash(&env::join_paths([&system]).unwrap(), &system_root);
        fs::remove_dir_all(&root).unwrap();
        assert_eq!(found, Some(git_bin.join("bash.exe")));
        assert_eq!(alone, None);
    }

    #[test]
    fn a_crlf_lock_is_bumped_and_an_unchanged_lock_is_an_error() {
        let lock = "version = 4\r\n\r\n[[package]]\r\nname = \"serde\"\r\nversion = \"0.1.0\"\r\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\r\n\r\n[[package]]\r\nname = \"barsql\"\r\nversion = \"0.1.0\"\r\n";
        let expected = lock.replacen("\"barsql\"\r\nversion = \"0.1.0\"", "\"barsql\"\r\nversion = \"2.0.0\"", 1);
        assert_eq!(set_lock_versions(lock, "0.1.0", "2.0.0"), Ok(expected));
        assert!(set_lock_versions(lock, "9.9.9", "10.0.0").is_err());
    }
}

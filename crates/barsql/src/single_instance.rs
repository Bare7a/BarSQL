use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use interprocess::local_socket::{
    GenericFilePath, GenericNamespaced, Listener, ListenerOptions, Name, Stream, prelude::*,
};

// One process per data folder. A later launch hands its arguments to the first one and exits.
pub enum Instance {
    First(Option<Listener>),
    Later,
}

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &b| (hash ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3))
}

// How long a later launch waits for the running one to confirm it took the arguments.
const ACK_WAIT: Duration = Duration::from_secs(5);

fn socket_id(data_dir: &Path) -> String {
    format!("eu.bare7a.barsql-{:016x}.sock", fnv1a(data_dir.to_string_lossy().as_bytes()))
}

// A per-user folder other accounts can't enter, so they can neither squat the socket nor connect to it.
// Only a folder that data folders share needs the id: macOS takes a socket path of 104 bytes at most.
fn socket_file(data_dir: &Path, runtime_dir: Option<PathBuf>) -> PathBuf {
    match runtime_dir.filter(|dir| dir.is_absolute()) {
        Some(dir) => dir.join(socket_id(data_dir)),
        None => data_dir.join("barsql.sock"),
    }
}

fn name(data_dir: &Path) -> std::io::Result<Name<'static>> {
    if cfg!(windows) {
        socket_id(data_dir).to_ns_name::<GenericNamespaced>()
    } else {
        socket_file(data_dir, std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from)).to_fs_name::<GenericFilePath>()
    }
}

// Make relative paths absolute here, in the working directory they were typed in.
pub fn claim(data_dir: &Path, args: &[String]) -> Instance {
    let Ok(socket) = name(data_dir) else { return Instance::First(None) };
    if let Ok(stream) = Stream::connect(socket.clone()) {
        let absolute: Vec<String> = args
            .iter()
            .map(|arg| {
                std::path::absolute(arg).map_or_else(|_| arg.clone(), |path: PathBuf| path.display().to_string())
            })
            .collect();
        if hand_over(stream, &absolute) {
            return Instance::Later;
        }
    }
    Instance::First(ListenerOptions::new().name(socket).try_overwrite(true).create_sync().ok())
}

// An instance that is shutting down closes the stream without answering, and this launch opens its own window.
fn hand_over(mut stream: Stream, args: &[String]) -> bool {
    let line = serde_json::to_string(args).unwrap_or_default() + "\n";
    if stream.write_all(line.as_bytes()).is_err() {
        return false;
    }
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut ack = String::new();
        let _ = tx.send(BufReader::new(stream).read_line(&mut ack).is_ok_and(|read| read > 0));
    });
    rx.recv_timeout(ACK_WAIT).unwrap_or(false)
}

// `on_args` returns false when it can't take them, and the later launch opens its own window.
pub fn serve(listener: Listener, on_args: impl Fn(Vec<String>) -> bool + Send + 'static) {
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            if reader.read_line(&mut line).is_ok()
                && let Ok(args) = serde_json::from_str::<Vec<String>>(line.trim())
                && on_args(args)
            {
                let _ = reader.get_mut().write_all(b"\n");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader};
    use std::path::PathBuf;

    use interprocess::local_socket::prelude::*;

    use super::{Instance, claim, serve, socket_file};

    #[test]
    fn arguments_an_instance_never_answers_open_a_window_of_their_own() {
        let dir = tempfile::tempdir().unwrap();
        let Instance::First(Some(listener)) = claim(dir.path(), &[]) else { panic!("the first launch listens") };
        // An instance on its way out reads the arguments and closes the stream unanswered.
        std::thread::spawn(move || {
            if let Some(Ok(stream)) = listener.incoming().next() {
                let _ = BufReader::new(stream).read_line(&mut String::new());
            }
        });
        assert!(matches!(claim(dir.path(), &["notes.db".into()]), Instance::First(_)));
    }

    #[test]
    fn arguments_an_instance_cannot_take_open_a_window_of_their_own() {
        let dir = tempfile::tempdir().unwrap();
        let Instance::First(Some(listener)) = claim(dir.path(), &[]) else { panic!("the first launch listens") };
        serve(listener, |_| false);
        assert!(matches!(claim(dir.path(), &["notes.db".into()]), Instance::First(_)));
    }

    #[test]
    fn the_socket_file_sits_in_a_private_folder() {
        let (data, runtime) = (std::env::temp_dir().join("BarSQL-data"), std::env::temp_dir().join("run"));
        assert!(socket_file(&data, None).starts_with(&data));
        assert!(socket_file(&data, Some(runtime.clone())).starts_with(&runtime));
        assert!(
            socket_file(&data, Some(PathBuf::from("run"))).starts_with(&data),
            "a relative XDG_RUNTIME_DIR is ignored"
        );
        assert_ne!(socket_file(&runtime, Some(runtime.clone())), socket_file(&data, Some(runtime.clone())));
    }

    #[test]
    fn the_socket_path_fits_under_a_long_home_folder() {
        let home = PathBuf::from("/Users").join("n".repeat(32));
        let socket = socket_file(&home.join("Library/Application Support/BarSQL-data"), None);
        assert!(socket.as_os_str().len() <= 104, "{} bytes", socket.as_os_str().len());
    }

    #[test]
    fn a_later_launch_hands_over_its_arguments() {
        let dir = tempfile::tempdir().unwrap();
        let Instance::First(Some(listener)) = claim(dir.path(), &[]) else { panic!("the first launch listens") };
        let (tx, rx) = std::sync::mpsc::channel();
        serve(listener, move |args| tx.send(args).is_ok());
        assert!(matches!(claim(dir.path(), &["notes.db".into()]), Instance::Later));
        let args = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        assert!(args[0].ends_with("notes.db") && std::path::Path::new(&args[0]).is_absolute(), "{args:?}");
        let other = tempfile::tempdir().unwrap();
        assert!(matches!(claim(other.path(), &[]), Instance::First(Some(_))), "another data folder runs on its own");
    }
}

//! The command line program as a client and as a server, the way two computers use it.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};

const CLI: &str = env!("CARGO_BIN_EXE_zipline-cli");

struct Test {
    dir: PathBuf,
    server: Child,
}

impl Drop for Test {
    fn drop(&mut self) {
        // Removes the password again, which Windows keeps outside of the folder.
        let _ = run(&self.dir, &["forget", "nas"], "");
        let _ = self.server.kill();
        let _ = self.server.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn run(dir: &Path, args: &[&str], input: &str) -> Output {
    let mut c = Command::new(CLI);
    c.args(args).current_dir(dir).env("ZIPLINE_CONFIG", dir.join("client")).env_remove("ZIPLINE_FROM_PASSWORD").env_remove("ZIPLINE_TO_PASSWORD");
    let mut c = c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    // The program may end without reading.
    let _ = c.stdin.take().unwrap().write_all(input.as_bytes());
    c.wait_with_output().unwrap()
}

#[test]
fn add_once_then_copy_by_name() {
    let dir = std::env::temp_dir().join(format!("zipline-cli-{}", std::process::id()));
    fs::create_dir_all(dir.join("shared/sub")).unwrap();
    fs::write(dir.join("shared/sub/there.txt"), b"there").unwrap();
    fs::write(dir.join("here.txt"), b"here").unwrap();
    let code = zipline::link::new_code();
    let mut server = Command::new(CLI);
    server.args(["share", "shared", "--writable", "--bind", "127.0.0.1", "--port", "0"]).current_dir(&dir);
    let mut server = server.env("ZIPLINE_CODE", &code).env("ZIPLINE_CONFIG", dir.join("server")).stdout(Stdio::piped()).spawn().unwrap();
    let lines = BufReader::new(server.stdout.take().unwrap()).lines().map_while(Result::ok);
    let address = lines.filter_map(|l| l.strip_prefix("Address").map(|a| a.trim().to_string())).next().unwrap();
    let t = Test { dir, server };
    let good = |args: &[&str], input: &str| {
        let o = run(&t.dir, args, input);
        assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    let bad = |args: &[&str], input: &str, reason: &str| {
        let o = run(&t.dir, args, input);
        let e = String::from_utf8_lossy(&o.stderr).into_owned();
        assert!(!o.status.success() && e.contains(reason), "{args:?}: {e}");
    };

    bad(&["add", "nas", &address], &zipline::link::new_code(), "code is wrong");
    bad(&["ls", "nas:"], "", "Nothing is remembered as nas");
    bad(&["add", "n", &address], &code, "at least two characters");
    good(&["add", "nas", &address], &format!("{code}\n"));
    // Neither the list nor the file with the places shows the code.
    assert!(good(&["places"], "").contains("nas:"));
    for f in ["places.json"] {
        assert!(!fs::read_to_string(t.dir.join("client").join(f)).unwrap().contains(&code));
    }
    let l = good(&["ls", "nas:"], "");
    assert!(l.contains("sub/") && l.contains("1 items"), "{l}");
    assert!(good(&["ls", "NAS:/sub"], "").contains("there.txt"));

    good(&["copy", "here.txt", "nas:/sub"], "");
    assert_eq!(fs::read(t.dir.join("shared/sub/here.txt")).unwrap(), b"here");
    good(&["copy", "nas:sub", "back"], "");
    assert_eq!(fs::read(t.dir.join("back/sub/there.txt")).unwrap(), b"there");

    // Adding it again replaces it.
    good(&["add", "Nas", &address], &code);
    assert_eq!(good(&["places"], "").lines().count(), 1);
    good(&["forget", "nas"], "");
    bad(&["ls", "nas:"], "", "Nothing is remembered as nas");
}

/// Scripts and service managers may close the output, which must not end what is running.
#[test]
fn nobody_has_to_read_the_output() {
    let mut c = Command::new(CLI).arg("help").stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    drop(c.stdout.take());
    let o = c.wait_with_output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
}

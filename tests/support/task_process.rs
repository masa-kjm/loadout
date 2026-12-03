//! A standalone native child for task acceptance tests.

use std::{
    env, fs,
    io::{self, Write},
    process, thread,
    time::Duration,
};

fn main() {
    let args = env::args().skip(1).collect::<Vec<_>>();
    let args = args.iter().map(String::as_str).collect::<Vec<_>>();
    let mut remaining = args.as_slice();
    let mut locked_files = Vec::new();
    while !remaining.is_empty() {
        remaining = match remaining {
            ["write", path, contents, rest @ ..] => {
                fs::write(path, contents).unwrap();
                rest
            }
            ["append", path, contents, rest @ ..] => {
                fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                    .unwrap()
                    .write_all(contents.as_bytes())
                    .unwrap();
                rest
            }
            ["lock-and-write", path, contents, rest @ ..] => {
                let mut file = fs::File::create_new(path).unwrap();
                file.lock().unwrap();
                file.write_all(contents.as_bytes()).unwrap();
                locked_files.push(file);
                rest
            }
            ["remove", path, rest @ ..] => {
                fs::remove_file(path).unwrap();
                rest
            }
            ["record-task", role, effect, ..] => record_task(&args, role, effect),
            ["exists", path] => process::exit(i32::from(!fs::exists(path).unwrap())),
            ["exit", code] => process::exit(code.parse().unwrap()),
            ["sleep", seconds, rest @ ..] => {
                thread::sleep(Duration::from_secs(seconds.parse().unwrap()));
                rest
            }
            ["stdout", prefix, zeros, suffix, rest @ ..] => {
                write_output(io::stdout().lock(), prefix, zeros, suffix);
                rest
            }
            ["stderr", prefix, zeros, suffix, rest @ ..] => {
                write_output(io::stderr().lock(), prefix, zeros, suffix);
                rest
            }
            _ => panic!("invalid task fixture arguments: {remaining:?}"),
        };
    }
}

fn record_task(arguments: &[&str], role: &str, effect: &str) -> ! {
    let mut log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(format!("{effect}.{role}.argv"))
        .unwrap();
    writeln!(log, "{arguments:?}").unwrap();
    match role {
        "observe" => process::exit(i32::from(!fs::exists(effect).unwrap())),
        "apply" => fs::write(effect, "applied").unwrap(),
        "remove" => fs::remove_file(effect).unwrap(),
        _ => panic!("invalid task fixture role: {role}"),
    }
    process::exit(0);
}

fn write_output(mut stream: impl Write, prefix: &str, zeros: &str, suffix: &str) {
    stream.write_all(prefix.as_bytes()).unwrap();
    stream
        .write_all(&vec![b'0'; zeros.parse().unwrap()])
        .unwrap();
    stream.write_all(suffix.as_bytes()).unwrap();
    stream.flush().unwrap();
}

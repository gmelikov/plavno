use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::PathBuf,
    process,
};

fn worker() {
    let directory = PathBuf::from(std::env::var_os("PLAVNO_YTDLP_FIXTURE_DIR").unwrap());
    println!(r#"{{"ready":true}}"#);
    for line in std::io::stdin().lines() {
        let id = line.unwrap();
        writeln!(
            OpenOptions::new()
                .append(true)
                .create(true)
                .open(directory.join("worker-calls"))
                .unwrap(),
            "{} {id}",
            process::id()
        )
        .unwrap();
        match id.as_str() {
            "blocked0000" => std::thread::sleep(std::time::Duration::from_secs(10)),
            "failure0000" => return,
            "limited0000" => println!(r#"{{"errors":"HTTP Error 429 Retry-After: 120"}}"#),
            _ => println!(
                r#"{{"info":{{"url":"https://cdn.test/audio","protocol":"https","ext":"m4a"}}}}"#
            ),
        }
    }
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("-I") {
        return worker();
    }
    let directory = PathBuf::from(std::env::var_os("PLAVNO_YTDLP_FIXTURE_DIR").unwrap());
    let calls = directory.join("calls");
    let number = fs::read_to_string(&calls)
        .unwrap_or_default()
        .lines()
        .count()
        + 1;
    writeln!(
        OpenOptions::new()
            .append(true)
            .create(true)
            .open(calls)
            .unwrap(),
        "{}",
        std::env::args().skip(1).collect::<Vec<_>>().join("\0")
    )
    .unwrap();
    let read =
        |suffix: &str| fs::read(directory.join(format!("{number}.{suffix}"))).unwrap_or_default();
    if directory.join("block").exists() {
        std::thread::sleep(std::time::Duration::from_secs(10));
    }
    std::io::stdout().write_all(&read("json")).unwrap();
    std::io::stderr().write_all(&read("err")).unwrap();
    let status = fs::read_to_string(directory.join(format!("{number}.status")))
        .unwrap_or_default()
        .trim()
        .parse()
        .unwrap_or(0);
    process::exit(status);
}

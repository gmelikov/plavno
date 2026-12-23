use super::*;
use crossterm::{
    event::{DisableBracketedPaste, EnableBracketedPaste},
    execute, terminal,
};
use std::io::IsTerminal;

const LIMIT: usize = 1024 * 1024;

struct HiddenInput;

impl Drop for HiddenInput {
    fn drop(&mut self) {
        let _ = execute!(io::stderr(), DisableBracketedPaste);
        let _ = terminal::disable_raw_mode();
        eprintln!();
    }
}

fn read_input() -> Result<String> {
    let mut input = String::new();
    if !io::stdin().is_terminal() {
        io::stdin()
            .take(LIMIT as u64 + 1)
            .read_to_string(&mut input)?;
    } else {
        terminal::enable_raw_mode()?;
        let _guard = HiddenInput;
        execute!(io::stderr(), EnableBracketedPaste)?;
        eprint!(
            "Paste your YouTube Netscape cookie file or JSON profile (hidden). Ctrl+D to save, Enter for a new line, Ctrl+C to cancel: "
        );
        input = read_hidden(io::stdin().lock())?;
    }
    ensure!(input.len() <= LIMIT, "YouTube login input exceeds 1 MiB");
    Ok(input)
}

// Read the stream directly so large pastes also work without bracketed paste.
fn read_hidden(reader: impl io::BufRead) -> Result<String> {
    let mut bytes = Vec::new();
    let mut stream = reader.bytes();
    loop {
        let byte = stream
            .next()
            .context("Login cancelled before confirmation")??;
        match byte {
            3 => anyhow::bail!("Login cancelled"),
            4 => break,
            8 | 127 => {
                bytes.pop();
            }
            _ => {
                bytes.push(if byte == b'\r' { b'\n' } else { byte });
                if byte == b'~' && (bytes.ends_with(b"\x1b[200~") || bytes.ends_with(b"\x1b[201~"))
                {
                    bytes.truncate(bytes.len() - 6);
                }
            }
        }
        ensure!(bytes.len() <= LIMIT, "YouTube login input exceeds 1 MiB");
    }
    String::from_utf8(bytes).map_err(|_| anyhow::anyhow!("Invalid UTF-8 login input"))
}

pub(super) fn login(path: &Path) -> Result<()> {
    let input = read_input()?;
    let input = input.trim_start_matches('\u{feff}');
    let existing = crate::backend::web::profile(path).unwrap_or_default();
    if input.trim_start().starts_with('{') {
        let profile = parse_profile(input)?;
        save_private(path, &serde_json::to_vec(&profile)?)?;
        if existing["cookies"] != profile["cookies"] {
            remove_managed_cookies(path, "ytmusic", &existing, "paste");
        }
    } else {
        let cookies = crate::backend::YouTube::import_cookies(input)?;
        save_cookie_profile(
            path,
            "ytmusic",
            &existing,
            serde_json::json!({}),
            &cookies,
            "paste",
        )?;
    }
    println!("Profile saved. Start playback with: plavno --source ytmusic");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_breaks_between_paste_events_never_submit_input() {
        let input = "\x1b[200~first\x1b[201~\r\x1b[200~last\x1b[201~\n";
        assert!(read_hidden(input.as_bytes()).is_err());
        assert_eq!(
            read_hidden(format!("{input}\x04").as_bytes()).unwrap(),
            "first\nlast\n"
        );
        assert_eq!(read_hidden(b"{\r}\r\x04".as_slice()).unwrap(), "{\n}\n");
    }

    #[test]
    fn hidden_input_requires_confirmation_and_preserves_multiline_pastes() {
        let sample = format!("# Netscape HTTP Cookie File\n\n{}\n", "x".repeat(8192));
        for input in [
            format!("{sample}\x04"),
            format!("\x1b[200~{sample}\x1b[201~\x04"),
        ] {
            assert_eq!(read_hidden(input.as_bytes()).unwrap(), sample);
        }
        assert!(read_hidden(sample.as_bytes()).is_err());
        assert!(read_hidden(format!("{sample}\x03").as_bytes()).is_err());
    }
}
